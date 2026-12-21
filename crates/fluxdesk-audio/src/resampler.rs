/// Real-time stereo cubic resampler for converting arbitrary OS device rates
/// (e.g. 44.1 kHz, 48 kHz, 96 kHz, mono/multi-channel) to 48 kHz stereo and applying
/// subtle playback catch-up with continuous cross-chunk Catmull-Rom lookahead.
#[derive(Debug, Clone)]
pub struct StereoResampler {
    /// Fractional read cursor relative to `buf` (in stereo frames).
    phase: f64,
    /// Persistent stereo frame ring holding a 3-frame cross-chunk window (`idx-1, idx, idx+1, idx+2`)
    /// so Catmull-Rom interpolation never clamps at chunk edges and introduces zero boundary clicks.
    buf: Vec<(f32, f32)>,
    initialized: bool,
}

impl Default for StereoResampler {
    fn default() -> Self {
        Self::new()
    }
}

impl StereoResampler {
    pub fn new() -> Self {
        Self {
            phase: 0.0,
            buf: Vec::with_capacity(2048),
            initialized: false,
        }
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.buf.clear();
        self.initialized = false;
    }

    /// Downmix/upmix interleaved `in_channels` PCM at `in_rate` into `out_rate`
    /// stereo interleaved `f32`, applying `speed_ratio` (`1.0` nominal, `1.03` catch-up).
    pub fn process_into(
        &mut self,
        input: &[f32],
        in_channels: usize,
        in_rate: u32,
        out_rate: u32,
        speed_ratio: f32,
        out: &mut Vec<f32>,
    ) {
        let ch = in_channels.max(1);
        let frames = input.len() / ch;
        if frames == 0 || in_rate == 0 || out_rate == 0 {
            return;
        }

        // Fast path: exact rate match stereo at 1.0x speed with no buffered lookahead pending.
        if ch == 2 && in_rate == out_rate && (speed_ratio - 1.0).abs() < 1e-4 {
            // Flush any tiny tail left over if transitioning out of resampling mode.
            if self.buf.len() > 3 {
                let start = (self.phase.floor().max(1.0) as usize).min(self.buf.len());
                for &(l, r) in &self.buf[start..] {
                    out.push(l);
                    out.push(r);
                }
            }
            out.reserve(frames * 2);
            for f in 0..frames {
                let l = sanitize_sample(input[f * 2]);
                let r = sanitize_sample(input[f * 2 + 1]);
                out.push(l);
                out.push(r);
            }
            self.buf.clear();
            let last = (frames - 1) * 2;
            let last_lr = (
                sanitize_sample(input[last]),
                sanitize_sample(input[last + 1]),
            );
            // Seed 1 history sample so switching back to resampling stays phase-continuous.
            self.buf.push(last_lr);
            self.phase = 1.0;
            self.initialized = true;
            return;
        }

        // Append incoming frames downmixed/upmixed to stereo.
        if !self.initialized {
            let l0 = sanitize_sample(input[0]);
            let r0 = if ch >= 2 { sanitize_sample(input[1]) } else { l0 };
            self.buf.clear();
            // Seed `idx - 1` boundary sample so initial `phase = 1.0` starts cleanly at frame 0.
            self.buf.push((l0, r0));
            self.phase = 1.0;
            self.initialized = true;
        }
        self.buf.reserve(frames);
        for f in 0..frames {
            let base = f * ch;
            let l = sanitize_sample(input[base]);
            let r = if ch >= 2 {
                sanitize_sample(input[base + 1])
            } else {
                l
            };
            self.buf.push((l, r));
        }

        let step =
            (f64::from(in_rate) * f64::from(speed_ratio.clamp(0.5, 2.0))) / f64::from(out_rate);

        // Require `idx + 2 < buf.len()` so all 4 Catmull-Rom taps are genuine consecutive samples.
        while self.buf.len() >= 4 {
            let idx = self.phase.floor() as usize;
            if idx + 2 >= self.buf.len() {
                break;
            }
            let frac = (self.phase - (idx as f64)) as f32;
            let (l0, r0) = self.buf[idx - 1];
            let (l1, r1) = self.buf[idx];
            let (l2, r2) = self.buf[idx + 1];
            let (l3, r3) = self.buf[idx + 2];
            out.push(catmull_rom(l0, l1, l2, l3, frac).clamp(-1.0, 1.0));
            out.push(catmull_rom(r0, r1, r2, r3, frac).clamp(-1.0, 1.0));
            self.phase += step;
        }

        // Discard already-consumed frames while keeping `idx - 1` as index 0.
        let keep_from = (self.phase.floor() as usize).saturating_sub(1);
        if keep_from > 0 && keep_from <= self.buf.len() {
            self.buf.drain(..keep_from);
            self.phase -= keep_from as f64;
        }
    }
}

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * y1)
        + (-y0 + y2) * t
        + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
        + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_44100_mono_to_48000_stereo_and_supports_103x_catchup() {
        let mut r = StereoResampler::new();
        let in_44k: Vec<f32> = (0..441)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 44100.0).sin() * 0.5)
            .collect();
        let mut out = Vec::new();
        r.process_into(&in_44k, 1, 44_100, 48_000, 1.0, &mut out);
        let out_frames = out.len() / 2;
        assert!((out_frames as i32 - 480).abs() <= 4, "got {out_frames} frames");

        let mut catchup_out = Vec::new();
        let stereo_48k = vec![0.25f32; 480 * 2];
        r.reset();
        r.process_into(&stereo_48k, 2, 48_000, 48_000, 1.03, &mut catchup_out);
        let catchup_frames = catchup_out.len() / 2;
        assert!(catchup_frames < 480 && catchup_frames >= 460, "got {catchup_frames}");
    }

    #[test]
    fn cross_chunk_resampling_has_no_boundary_clicks() {
        let mut r = StereoResampler::new();
        let mut out = Vec::new();
        // Feed 44.1kHz sine wave in small 5ms-ish chunks (220 frames each).
        let total = 220 * 10;
        let full: Vec<f32> = (0..total)
            .flat_map(|i| {
                let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 44100.0).sin() * 0.5;
                [s, s]
            })
            .collect();
        for chunk in full.chunks(220 * 2) {
            r.process_into(chunk, 2, 44_100, 48_000, 1.0, &mut out);
        }
        // Adjacent samples of a 440 Hz sine at 48 kHz change by at most ~0.03; a boundary click would spike.
        let mut max_step = 0.0f32;
        for w in out.chunks_exact(2).collect::<Vec<_>>().windows(2) {
            max_step = max_step.max((w[1][0] - w[0][0]).abs());
        }
        assert!(max_step < 0.05, "detected resampling discontinuity step={max_step}");
    }
}
