#![cfg(target_os = "macos")]

use std::cell::OnceCell;
use std::ffi::{CStr, c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use block2::RcBlock;
use objc2::encode::{Encode, Encoding};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSArray, NSError, NSString};
use tracing::{info, warn};

use crate::macos_cursor::MacOsCursorTracker;
use crate::{
    CaptureConfig, CapturePixelFormat, CaptureRotation, CaptureTick, CapturedFrame, ScreenCapturer,
};

type CGDirectDisplayID = u32;
type IOSurfaceRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CFDictionaryRef = *const c_void;
type CFArrayRef = *const c_void;
type CFStringRef = *const c_void;
type DispatchQueueRef = *mut c_void;

// kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ('420f')
const K_CV_PIXEL_FORMAT_420F: u32 = 0x3432_3066;
// SCStreamOutputTypeScreen = 0
const SC_STREAM_OUTPUT_TYPE_SCREEN: isize = 0;
// SCFrameStatusComplete = 0
const SC_FRAME_STATUS_COMPLETE: isize = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct CmTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

unsafe impl Encode for CmTime {
    const ENCODING: Encoding = Encoding::Struct(
        "?",
        &[
            i64::ENCODING,
            i32::ENCODING,
            u32::ENCODING,
            i64::ENCODING,
        ],
    );
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferCreateWithIOSurface(
        allocator: *const c_void,
        surface: IOSurfaceRef,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetImageBuffer(sbuf: CMSampleBufferRef) -> CVPixelBufferRef;
    fn CMSampleBufferGetSampleAttachmentsArray(sbuf: CMSampleBufferRef, create: bool) -> CFArrayRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGColorSpaceSRGB: CFStringRef;
    static kCGDisplayStreamYCbCrMatrix_ITU_R_709_2: CFStringRef;
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayIsAsleep(display: CGDirectDisplayID) -> u32;
    fn CGDisplayPixelsWide(display: CGDirectDisplayID) -> usize;
    fn CGDisplayPixelsHigh(display: CGDirectDisplayID) -> usize;
    fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> *mut c_void;
    fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
    fn CGDisplayModeRelease(mode: *mut c_void);
    fn CGPreflightScreenCaptureAccess() -> bool;
}

#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {
    static SCStreamFrameInfoStatus: CFStringRef;
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueueRef;
    fn dispatch_release(object: DispatchQueueRef);
}

struct SckOutputCallbackState {
    frame_tx: SyncSender<CapturedFrame>,
    started_at: Instant,
    stream_stopped: Arc<AtomicBool>,
}

#[derive(Default)]
struct SckDelegateIvars {
    state: OnceCell<Arc<SckOutputCallbackState>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "FluxDeskSckStreamOutput"]
    #[ivars = SckDelegateIvars]
    struct SckStreamOutputDelegate;

    impl SckStreamOutputDelegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_sample_buffer(
            &self,
            _stream: *mut AnyObject,
            sample_buffer: CMSampleBufferRef,
            output_type: isize,
        ) {
            if output_type != SC_STREAM_OUTPUT_TYPE_SCREEN || sample_buffer.is_null() {
                return;
            }
            if !is_sample_buffer_complete(sample_buffer) {
                return;
            }
            let Some(state) = self.ivars().state.get() else {
                return;
            };
            let pb = unsafe { CMSampleBufferGetImageBuffer(sample_buffer) };
            if pb.is_null() {
                return;
            }
            let pts_us = state.started_at.elapsed().as_micros() as u64;
            let Some(frame) = MacOsSckCapturer::retain_cv_pixel_buffer(pb, pts_us) else {
                return;
            };
            // Non-blocking send: if queue is full, drop the newly captured frame immediately
            // (its Drop releases the retained CVPixelBuffer) so the SCK GCD queue never stalls.
            if let Err(TrySendError::Full(dropped)) = state.frame_tx.try_send(frame) {
                drop(dropped);
            }
        }

        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop_with_error(
            &self,
            _stream: *mut AnyObject,
            error: *mut NSError,
        ) {
            if let Some(state) = self.ivars().state.get() {
                state.stream_stopped.store(true, Ordering::Release);
            }
            if !error.is_null() {
                warn!(
                    "macOS ScreenCaptureKit stream stopped by system: {}",
                    describe_ns_error(error)
                );
            }
        }
    }
);

impl SckStreamOutputDelegate {
    fn new(state: Arc<SckOutputCallbackState>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SckDelegateIvars::default());
        let obj: Retained<Self> = unsafe { msg_send![super(this), init] };
        let _ = obj.ivars().state.set(state);
        obj
    }
}

fn is_sample_buffer_complete(sample_buffer: CMSampleBufferRef) -> bool {
    unsafe {
        let arr = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, false);
        if arr.is_null() || CFArrayGetCount(arr) == 0 {
            return true;
        }
        let dict = CFArrayGetValueAtIndex(arr, 0) as CFDictionaryRef;
        if dict.is_null() {
            return true;
        }
        let status_val = CFDictionaryGetValue(dict, SCStreamFrameInfoStatus);
        if status_val.is_null() {
            return true;
        }
        let status_obj = status_val as *const AnyObject;
        let status: isize = msg_send![status_obj, integerValue];
        status == SC_FRAME_STATUS_COMPLETE
    }
}

struct SckStreamHandle {
    stream: Retained<AnyObject>,
    _delegate: Retained<SckStreamOutputDelegate>,
    queue: DispatchQueueRef,
    stopped: Arc<AtomicBool>,
}

unsafe impl Send for SckStreamHandle {}

impl Drop for SckStreamHandle {
    fn drop(&mut self) {
        stop_sc_stream(&self.stream);
        if !self.queue.is_null() {
            unsafe {
                dispatch_release(self.queue);
            }
            self.queue = std::ptr::null_mut();
        }
    }
}

/// Zero-copy macOS screen capturer outputting IOSurface-backed `CVPixelBuffer` handles
/// (`kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`, `showsCursor = false`, `queueDepth = 3`,
/// physical Retina pixel dimensions) ready for direct `VTCompressionSessionEncodeFrame` input.
///
/// Uses macOS ScreenCaptureKit (`SCStream`) on macOS 12.3+ via `objc2` Objective-C runtime
/// dispatch and guarantees zero CPU frame readback.
pub struct MacOsSckCapturer {
    config: CaptureConfig,
    display_id: CGDirectDisplayID,
    phys_width: u32,
    phys_height: u32,
    frame_rx: Receiver<CapturedFrame>,
    frame_tx: SyncSender<CapturedFrame>,
    started_at: Instant,
    stream_guard: Option<SckStreamHandle>,
    last_recovery_attempt: Option<Instant>,
    cursor_tracker: MacOsCursorTracker,
}

unsafe impl Send for MacOsSckCapturer {}

impl MacOsSckCapturer {
    pub fn new(config: CaptureConfig) -> Result<Self> {
        Self::new_with_clock(config, Instant::now())
    }

    pub fn new_with_clock(config: CaptureConfig, started_at: Instant) -> Result<Self> {
        let has_tcc = unsafe { CGPreflightScreenCaptureAccess() };
        if !has_tcc {
            let perms = fluxdesk_platform::refresh_permissions_cache();
            if matches!(
                perms.screen_recording,
                fluxdesk_platform::PermissionState::RestartRequired
            ) {
                bail!(
                    "macOS Screen Recording TCC permission was granted, but FluxDesk must be restarted to activate screen capture"
                );
            }
            bail!(
                "macOS Screen Recording TCC permission not granted; enable FluxDesk in System Settings -> Privacy & Security -> Screen & System Audio Recording"
            );
        }

        let display_id = config
            .display_id
            .as_deref()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_else(|| unsafe { CGMainDisplayID() });

        let (initial_w, initial_h) = query_physical_display_pixels(display_id);
        // Bounded channel depth = 3 matching SCStreamConfiguration.queueDepth = 3
        let (frame_tx, frame_rx) = mpsc::sync_channel::<CapturedFrame>(3);

        let stream_guard = start_sc_stream(
            display_id,
            initial_w,
            initial_h,
            &config,
            frame_tx.clone(),
            started_at,
        )?;
        let (phys_width, phys_height) = {
            let (w, h) = query_physical_display_pixels(display_id);
            if w > 1 && h > 1 {
                (w, h)
            } else {
                (initial_w, initial_h)
            }
        };

        info!(
            "macOS ScreenCaptureKit capturer started: display={} {}x{} @{}fps (NV12 Full Range, queueDepth=3, showsCursor={})",
            display_id,
            phys_width,
            phys_height,
            config.target_fps,
            !config.capture_cursor_separately
        );

        Ok(Self {
            config,
            display_id,
            phys_width,
            phys_height,
            frame_rx,
            frame_tx,
            started_at,
            stream_guard: Some(stream_guard),
            last_recovery_attempt: None,
            cursor_tracker: MacOsCursorTracker::new(),
        })
    }

    /// Wrap an IOSurface emitted by `SCStreamOutput` (`CMSampleBufferGetImageBuffer`)
    /// into a zero-copy retained `CapturedFrame::GpuHandle` (`CVPixelBufferRef`).
    pub fn wrap_iosurface_zero_copy(surface: IOSurfaceRef, pts_us: u64) -> Option<CapturedFrame> {
        if surface.is_null() {
            return None;
        }
        let mut pb: CVPixelBufferRef = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreateWithIOSurface(std::ptr::null(), surface, std::ptr::null(), &mut pb)
        };
        if status != 0 || pb.is_null() {
            return None;
        }
        let width = unsafe { CVPixelBufferGetWidth(pb) as u32 };
        let height = unsafe { CVPixelBufferGetHeight(pb) as u32 };
        Some(CapturedFrame::GpuHandle {
            raw_ptr: pb as usize,
            width,
            height,
            format: CapturePixelFormat::Nv12,
            rotation: CaptureRotation::Identity,
            pts_us,
            dirty_rect_count: 1,
        })
    }

    /// Retain an existing `CVPixelBufferRef` from `CMSampleBufferGetImageBuffer` for zero-copy handoff.
    pub fn retain_cv_pixel_buffer(pb: CVPixelBufferRef, pts_us: u64) -> Option<CapturedFrame> {
        if pb.is_null() {
            return None;
        }
        unsafe {
            CFRetain(pb);
        }
        let width = unsafe { CVPixelBufferGetWidth(pb) as u32 };
        let height = unsafe { CVPixelBufferGetHeight(pb) as u32 };
        Some(CapturedFrame::GpuHandle {
            raw_ptr: pb as usize,
            width,
            height,
            format: CapturePixelFormat::Nv12,
            rotation: CaptureRotation::Identity,
            pts_us,
            dirty_rect_count: 1,
        })
    }
}

impl ScreenCapturer for MacOsSckCapturer {
    fn backend_name(&self) -> &'static str {
        "macos-screencapturekit-zerocopy"
    }

    fn acquire_next(&mut self, timeout_ms: u32) -> Result<CaptureTick> {
        // Automatically wake and restart SCStream if macOS stopped it during sleep/lock transition.
        let needs_restart = self
            .stream_guard
            .as_ref()
            .is_none_or(|g| g.stopped.load(Ordering::Acquire));
        if needs_restart
            && self
                .last_recovery_attempt
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.last_recovery_attempt = Some(Instant::now());
            let _ = self.recover_stalled();
        }

        let mut tick = CaptureTick::default();
        let wait = Duration::from_millis(u64::from(timeout_ms.max(1)));
        match self.frame_rx.recv_timeout(wait) {
            Ok(mut frame) => {
                // Drain to the latest frame so capture queue latency never exceeds 1 frame.
                // Dropping older CapturedFrame::GpuHandle values invokes CFRelease automatically.
                while let Ok(newer) = self.frame_rx.try_recv() {
                    frame = newer;
                }
                tick.frame = Some(frame);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                warn!("macOS ScreenCaptureKit frame stream disconnected");
            }
        }

        if self.config.capture_cursor_separately {
            let (shape, pos) = self.cursor_tracker.poll();
            tick.pointer_shape = shape;
            tick.pointer_position = pos;
        }

        Ok(tick)
    }

    fn recover_stalled(&mut self) -> Result<bool> {
        let _ = fluxdesk_platform::wake_display("FluxDesk ScreenCaptureKit recovery");
        self.stream_guard = None;
        while self.frame_rx.try_recv().is_ok() {}
        let (w, h) = query_physical_display_pixels(self.display_id);
        let new_guard = start_sc_stream(
            self.display_id,
            w,
            h,
            &self.config,
            self.frame_tx.clone(),
            self.started_at,
        )?;
        self.phys_width = w;
        self.phys_height = h;
        self.stream_guard = Some(new_guard);
        info!(
            "macOS ScreenCaptureKit capturer recovered: display={} {}x{} @{}fps",
            self.display_id, self.phys_width, self.phys_height, self.config.target_fps
        );
        Ok(true)
    }

    fn reconfigure(&mut self, config: CaptureConfig) -> Result<()> {
        let next_display = config
            .display_id
            .as_deref()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(self.display_id);
        let (w, h) = query_physical_display_pixels(next_display);

        // Fast path: when staying on the same display, update SCStreamConfiguration in-place
        // (changes target FPS / cursor mode / resolution without tearing down the stream).
        if next_display == self.display_id {
            if let Some(guard) = self.stream_guard.as_ref() {
                if update_sc_stream_configuration(&guard.stream, w, h, &config).is_ok() {
                    self.phys_width = w;
                    self.phys_height = h;
                    self.config = config;
                    info!(
                        "macOS ScreenCaptureKit stream updated in-place: display={} {}x{} @{}fps",
                        self.display_id, self.phys_width, self.phys_height, self.config.target_fps
                    );
                    return Ok(());
                }
            }
        }

        // Stop previous SCStream before restarting with new target display / fps / dimensions.
        self.stream_guard = None;
        while self.frame_rx.try_recv().is_ok() {}

        let new_guard = start_sc_stream(
            next_display,
            w,
            h,
            &config,
            self.frame_tx.clone(),
            self.started_at,
        )?;
        self.display_id = next_display;
        self.phys_width = w;
        self.phys_height = h;
        self.config = config;
        self.stream_guard = Some(new_guard);
        info!(
            "macOS ScreenCaptureKit capturer reconfigured: display={} {}x{} @{}fps",
            self.display_id, self.phys_width, self.phys_height, self.config.target_fps
        );
        Ok(())
    }
}

fn start_sc_stream(
    display_id: CGDirectDisplayID,
    phys_width: u32,
    phys_height: u32,
    config: &CaptureConfig,
    frame_tx: SyncSender<CapturedFrame>,
    started_at: Instant,
) -> Result<SckStreamHandle> {
    if unsafe { CGDisplayIsAsleep(display_id) != 0 } {
        let _ = fluxdesk_platform::wake_display("FluxDesk ScreenCaptureKit wake");
    }

    autoreleasepool(|_| {
        // When a Mac was locked and its display went to sleep, WindowServer may take
        // 200-1500ms after IOPMAssertionDeclareUserActivity to re-publish SCDisplay entries.
        let mut last_err: Option<anyhow::Error> = None;
        let mut found_display: Option<Retained<AnyObject>> = None;
        for attempt in 0..10 {
            if attempt > 0 {
                if attempt == 1 {
                    let _ = fluxdesk_platform::wake_display("FluxDesk ScreenCaptureKit retry wake");
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            match query_shareable_content().and_then(|content| find_sc_display(&content, display_id))
            {
                Ok(disp) => {
                    found_display = Some(disp);
                    break;
                }
                Err(err) => {
                    let msg = err.to_string();
                    let retryable = msg.contains("zero displays")
                        || msg.contains("not found in SCShareableContent");
                    last_err = Some(err);
                    if !retryable {
                        break;
                    }
                }
            }
        }
        let display = match found_display {
            Some(d) => d,
            None => {
                let err = last_err.unwrap_or_else(|| {
                    anyhow::anyhow!("SCShareableContent returned zero displays")
                });
                if fluxdesk_platform::is_screen_locked() {
                    bail!(
                        "macOS 当前处于锁屏状态，系统未开放画面采集，请解锁 Mac 后重试 ({err})"
                    );
                }
                return Err(err);
            }
        };

        let filter_cls = AnyClass::get(c"SCContentFilter")
            .ok_or_else(|| anyhow::anyhow!("SCContentFilter class unavailable"))?;
        let cfg_cls = AnyClass::get(c"SCStreamConfiguration")
            .ok_or_else(|| anyhow::anyhow!("SCStreamConfiguration class unavailable"))?;
        let stream_cls = AnyClass::get(c"SCStream")
            .ok_or_else(|| anyhow::anyhow!("SCStream class unavailable"))?;

        unsafe {
            let empty_windows = NSArray::<AnyObject>::new();
            let filter_alloc: *mut AnyObject = msg_send![filter_cls, alloc];
            let filter: Option<Retained<AnyObject>> = Retained::from_raw(msg_send![
                filter_alloc,
                initWithDisplay: &*display,
                excludingWindows: &*empty_windows
            ]);
            let Some(filter) = filter else {
                bail!("failed to initialize SCContentFilter for display {display_id}");
            };

            let cfg_alloc: *mut AnyObject = msg_send![cfg_cls, alloc];
            let sc_cfg: Option<Retained<AnyObject>> =
                Retained::from_raw(msg_send![cfg_alloc, init]);
            let Some(sc_cfg) = sc_cfg else {
                bail!("failed to initialize SCStreamConfiguration");
            };

            let (actual_w, actual_h) = {
                let (w, h) = query_physical_display_pixels(display_id);
                if w > 1 && h > 1 {
                    (w, h)
                } else {
                    (phys_width, phys_height)
                }
            };
            let min_interval = sck_min_frame_interval(config.target_fps);
            let _: () = msg_send![&*sc_cfg, setWidth: actual_w as usize];
            let _: () = msg_send![&*sc_cfg, setHeight: actual_h as usize];
            let _: () = msg_send![&*sc_cfg, setPixelFormat: K_CV_PIXEL_FORMAT_420F];
            let _: () = msg_send![&*sc_cfg, setColorSpaceName: kCGColorSpaceSRGB];
            let _: () = msg_send![&*sc_cfg, setColorMatrix: kCGDisplayStreamYCbCrMatrix_ITU_R_709_2];
            let _: () = msg_send![&*sc_cfg, setShowsCursor: Bool::new(!config.capture_cursor_separately)];
            let _: () = msg_send![&*sc_cfg, setQueueDepth: 3isize];
            let _: () = msg_send![&*sc_cfg, setMinimumFrameInterval: min_interval];
            let _: () = msg_send![&*sc_cfg, setScalesToFit: Bool::NO];

            let stopped = Arc::new(AtomicBool::new(false));
            let delegate = SckStreamOutputDelegate::new(Arc::new(SckOutputCallbackState {
                frame_tx,
                started_at,
                stream_stopped: Arc::clone(&stopped),
            }));

            let stream_alloc: *mut AnyObject = msg_send![stream_cls, alloc];
            let stream: Option<Retained<AnyObject>> = Retained::from_raw(msg_send![
                stream_alloc,
                initWithFilter: &*filter,
                configuration: &*sc_cfg,
                delegate: &*delegate
            ]);
            let Some(stream) = stream else {
                bail!("failed to initialize SCStream");
            };

            let label = CStr::from_bytes_with_nul(b"io.fluxdesk.sck.video\0").unwrap();
            let queue = dispatch_queue_create(label.as_ptr(), std::ptr::null());
            if queue.is_null() {
                bail!("dispatch_queue_create failed for ScreenCaptureKit video queue");
            }

            let mut ns_err: *mut NSError = std::ptr::null_mut();
            let added: Bool = msg_send![
                &*stream,
                addStreamOutput: &*delegate,
                type: SC_STREAM_OUTPUT_TYPE_SCREEN,
                sampleHandlerQueue: queue,
                error: &mut ns_err
            ];
            if !added.as_bool() {
                let err_msg = describe_ns_error(ns_err);
                dispatch_release(queue);
                bail!("SCStream addStreamOutput failed: {err_msg}");
            }

            let (start_tx, start_rx) = mpsc::sync_channel::<Result<(), String>>(1);
            let completion = RcBlock::new(move |err: *mut NSError| {
                let res = if err.is_null() {
                    Ok(())
                } else {
                    Err(describe_ns_error(err))
                };
                let _ = start_tx.send(res);
            });
            let _: () = msg_send![&*stream, startCaptureWithCompletionHandler: &*completion];

            match start_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => {}
                Ok(Err(msg)) => {
                    dispatch_release(queue);
                    bail!("SCStream startCaptureWithCompletionHandler failed: {msg}");
                }
                Err(_) => {
                    dispatch_release(queue);
                    bail!("SCStream startCaptureWithCompletionHandler timed out");
                }
            }

            Ok(SckStreamHandle {
                stream,
                _delegate: delegate,
                queue,
                stopped,
            })
        }
    })
}

/// Compute `SCStreamConfiguration.minimumFrameInterval` with a ~2 ms phase-aliasing slack
/// (capped at 20% of frame period) so WindowServer VSync callbacks landing slightly early
/// (e.g. 16.4 ms on a 60 Hz display) are never dropped by ScreenCaptureKit's strict threshold.
fn sck_min_frame_interval(target_fps: u32) -> CmTime {
    let fps = u64::from(target_fps.clamp(15, 240));
    let period_us = 1_000_000 / fps;
    let slack_us = 2_000u64.min(period_us / 5);
    let interval_us = period_us.saturating_sub(slack_us).max(1_000);
    CmTime {
        value: interval_us as i64,
        timescale: 1_000_000,
        flags: 1,
        epoch: 0,
    }
}

fn update_sc_stream_configuration(
    stream: &AnyObject,
    phys_width: u32,
    phys_height: u32,
    config: &CaptureConfig,
) -> Result<()> {
    autoreleasepool(|_| {
        let cfg_cls = AnyClass::get(c"SCStreamConfiguration")
            .ok_or_else(|| anyhow::anyhow!("SCStreamConfiguration class unavailable"))?;
        unsafe {
            let cfg_alloc: *mut AnyObject = msg_send![cfg_cls, alloc];
            let sc_cfg: Option<Retained<AnyObject>> =
                Retained::from_raw(msg_send![cfg_alloc, init]);
            let Some(sc_cfg) = sc_cfg else {
                bail!("failed to initialize SCStreamConfiguration");
            };
            let min_interval = sck_min_frame_interval(config.target_fps);
            let _: () = msg_send![&*sc_cfg, setWidth: phys_width as usize];
            let _: () = msg_send![&*sc_cfg, setHeight: phys_height as usize];
            let _: () = msg_send![&*sc_cfg, setPixelFormat: K_CV_PIXEL_FORMAT_420F];
            let _: () = msg_send![&*sc_cfg, setColorSpaceName: kCGColorSpaceSRGB];
            let _: () = msg_send![&*sc_cfg, setColorMatrix: kCGDisplayStreamYCbCrMatrix_ITU_R_709_2];
            let _: () = msg_send![&*sc_cfg, setShowsCursor: Bool::new(!config.capture_cursor_separately)];
            let _: () = msg_send![&*sc_cfg, setQueueDepth: 3isize];
            let _: () = msg_send![&*sc_cfg, setMinimumFrameInterval: min_interval];
            let _: () = msg_send![&*sc_cfg, setScalesToFit: Bool::NO];

            let (tx, rx) = mpsc::sync_channel::<Result<(), String>>(1);
            let completion = RcBlock::new(move |err: *mut NSError| {
                let res = if err.is_null() {
                    Ok(())
                } else {
                    Err(describe_ns_error(err))
                };
                let _ = tx.send(res);
            });
            let _: () = msg_send![
                stream,
                updateConfiguration: &*sc_cfg,
                completionHandler: &*completion
            ];
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => Ok(()),
                Ok(Err(msg)) => bail!("SCStream updateConfiguration failed: {msg}"),
                Err(_) => bail!("SCStream updateConfiguration timed out"),
            }
        }
    })
}

fn stop_sc_stream(stream: &AnyObject) {
    let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
    let completion = RcBlock::new(move |_err: *mut NSError| {
        let _ = stop_tx.send(());
    });
    unsafe {
        let _: () = msg_send![stream, stopCaptureWithCompletionHandler: &*completion];
    }
    let _ = stop_rx.recv_timeout(Duration::from_secs(2));
}

fn query_shareable_content() -> Result<Retained<AnyObject>> {
    let cls = AnyClass::get(c"SCShareableContent")
        .ok_or_else(|| anyhow::anyhow!("ScreenCaptureKit SCShareableContent unavailable (requires macOS 12.3+)"))?;

    let (tx, rx) = mpsc::sync_channel::<Result<Retained<AnyObject>, String>>(1);
    let completion = RcBlock::new(move |content: *mut AnyObject, err: *mut NSError| {
        let res = if !err.is_null() {
            Err(describe_ns_error(err))
        } else if content.is_null() {
            Err("SCShareableContent returned null".to_string())
        } else {
            match unsafe { Retained::retain(content) } {
                Some(retained) => Ok(retained),
                None => Err("failed to retain SCShareableContent".to_string()),
            }
        };
        let _ = tx.send(res);
    });

    unsafe {
        let _: () = msg_send![
            cls,
            getShareableContentExcludingDesktopWindows: Bool::NO,
            onScreenWindowsOnly: Bool::NO,
            completionHandler: &*completion
        ];
    }

    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(content)) => Ok(content),
        Ok(Err(msg)) => bail!("SCShareableContent query failed: {msg}"),
        Err(_) => bail!("SCShareableContent query timed out"),
    }
}

fn find_sc_display(content: &AnyObject, target_id: CGDirectDisplayID) -> Result<Retained<AnyObject>> {
    unsafe {
        let displays: *mut AnyObject = msg_send![content, displays];
        if displays.is_null() {
            bail!("SCShareableContent.displays returned null");
        }
        let count: usize = msg_send![displays, count];
        if count == 0 {
            bail!("SCShareableContent returned zero displays");
        }
        let mut fallback: Option<Retained<AnyObject>> = None;
        for idx in 0..count {
            let disp: *mut AnyObject = msg_send![displays, objectAtIndex: idx];
            if disp.is_null() {
                continue;
            }
            let id: u32 = msg_send![disp, displayID];
            if id == target_id {
                if let Some(retained) = Retained::retain(disp) {
                    return Ok(retained);
                }
            }
            if fallback.is_none() {
                fallback = Retained::retain(disp);
            }
        }
        fallback.ok_or_else(|| anyhow::anyhow!("target display {target_id} not found in SCShareableContent"))
    }
}

fn describe_ns_error(err: *mut NSError) -> String {
    if err.is_null() {
        return "unknown ScreenCaptureKit error".to_string();
    }
    unsafe {
        let desc: Retained<NSString> = msg_send![err, localizedDescription];
        desc.to_string()
    }
}

fn query_physical_display_pixels(display_id: CGDirectDisplayID) -> (u32, u32) {
    unsafe {
        let mode = CGDisplayCopyDisplayMode(display_id);
        if !mode.is_null() {
            let pw = CGDisplayModeGetPixelWidth(mode) as u32;
            let ph = CGDisplayModeGetPixelHeight(mode) as u32;
            CGDisplayModeRelease(mode);
            if pw > 0 && ph > 0 {
                return (pw, ph);
            }
        }
        (
            CGDisplayPixelsWide(display_id).max(1) as u32,
            CGDisplayPixelsHigh(display_id).max(1) as u32,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_display_pixels_nonzero_for_main_display() {
        let main = unsafe { CGMainDisplayID() };
        let (w, h) = query_physical_display_pixels(main);
        assert!(w > 0 && h > 0);
    }

    #[test]
    fn sck_classes_are_present_on_macos() {
        assert!(AnyClass::get(c"SCShareableContent").is_some());
        assert!(AnyClass::get(c"SCContentFilter").is_some());
        assert!(AnyClass::get(c"SCStreamConfiguration").is_some());
        assert!(AnyClass::get(c"SCStream").is_some());
    }
}
