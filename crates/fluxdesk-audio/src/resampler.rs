/// Real-time stereo linear/cubic resampler for converting arbitrary OS device rates
/// (e.g. 44.1 kHz, 48 kHz, 96 kHz, mono/multi-channel) to 48 kHz stereo and applying
/// subtle 1.03x playback catch-up when audio lags video > 30 ms.
#[derive(Debug, Clone)]
pub struct StereoResampler {
    phase: f64,
    prev_l: f32,
    prev_r: f32,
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
            prev_l: 0.0,
            prev_r: 0.0,
            initialized: false,
        }
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_l = 0.0;
        self.prev_r = 0.0;
        self.initialized = false;
    }

    /// Downmix/upmix interleaved `in_channels` PCM at `in_rate` into 48 kHz (or `out_rate`)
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

        // Fast path: exact 48 kHz stereo with 1.0x speed
        if ch == 2 && in_rate == out_rate && (speed_ratio - 1.0).abs() < 1e-4 {
            out.extend_from_slice(&input[..frames * 2]);
            let last = (frames - 1) * 2;
            self.prev_l = input[last];
            self.prev_r = input[last + 1];
            self.initialized = true;
            self.phase = 0.0;
            return;
        }

        let step = (f64::from(in_rate) * f64::from(speed_ratio.clamp(0.5, 2.0))) / f64::from(out_rate);
        if !self.initialized {
            let l0 = input[0];
            let r0 = if ch >= 2 { input[1] } else { l0 };
            self.prev_l = l0;
            self.prev_r = r0;
            self.initialized = true;
        }
        let (prev_l, prev_r) = (self.prev_l, self.prev_r);
        let sample_lr = |frame_idx: isize| -> (f32, f32) {
            if frame_idx < 0 {
                return (prev_l, prev_r);
            }
            let base = (frame_idx as usize).min(frames - 1) * ch;
            let l = input[base];
            let r = if ch >= 2 { input[base + 1] } else { l };
            (l, r)
        };

        let frames_f = frames as f64;
        while self.phase < frames_f {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - (idx as f64)) as f32;
            let (l0, r0) = sample_lr(idx - 1);
            let (l1, r1) = sample_lr(idx);
            let (l2, r2) = sample_lr(idx + 1);
            let (l3, r3) = sample_lr(idx + 2);
            out.push(catmull_rom(l0, l1, l2, l3, frac).clamp(-1.0, 1.0));
            out.push(catmull_rom(r0, r1, r2, r3, frac).clamp(-1.0, 1.0));
            self.phase += step;
        }
        self.phase -= frames_f;
        let (last_l, last_r) = sample_lr((frames - 1) as isize);
        self.prev_l = last_l;
        self.prev_r = last_r;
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
        assert!((out_frames as i32 - 480).abs() <= 2, "got {out_frames} frames");

        let mut catchup_out = Vec::new();
        let stereo_48k = vec![0.25f32; 480 * 2];
        r.reset();
        r.process_into(&stereo_48k, 2, 48_000, 48_000, 1.03, &mut catchup_out);
        let catchup_frames = catchup_out.len() / 2;
        assert!(catchup_frames < 480 && catchup_frames >= 460, "got {catchup_frames}");
    }
}
