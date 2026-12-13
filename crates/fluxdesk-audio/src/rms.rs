/// Short-term RMS energy monitor used to:
/// 1) detect macOS Process Tap all-zero silent state caused by denied TCC permission;
/// 2) gate silent frames cleanly for low-bandwidth Opus DTX transmission.
#[derive(Debug, Clone)]
pub struct RmsSilenceDetector {
    consecutive_silent_frames: u32,
    consecutive_active_frames: u32,
    last_rms: f32,
    silence_threshold: f32,
}

impl Default for RmsSilenceDetector {
    fn default() -> Self {
        Self::new(1e-5)
    }
}

impl RmsSilenceDetector {
    pub fn new(silence_threshold: f32) -> Self {
        Self {
            consecutive_silent_frames: 0,
            consecutive_active_frames: 0,
            last_rms: 0.0,
            silence_threshold: silence_threshold.max(1e-7),
        }
    }

    /// Analyze a PCM buffer and return `true` if the frame contains audible signal.
    pub fn observe(&mut self, samples: &[f32]) -> bool {
        if samples.is_empty() {
            self.last_rms = 0.0;
            self.consecutive_silent_frames = self.consecutive_silent_frames.saturating_add(1);
            self.consecutive_active_frames = 0;
            return false;
        }
        let sum_sq: f64 = samples
            .iter()
            .map(|&s| {
                let v = f64::from(s);
                v * v
            })
            .sum();
        let rms = (sum_sq / (samples.len() as f64)).sqrt() as f32;
        self.last_rms = rms;
        if rms < self.silence_threshold {
            self.consecutive_silent_frames = self.consecutive_silent_frames.saturating_add(1);
            self.consecutive_active_frames = 0;
            false
        } else {
            self.consecutive_silent_frames = 0;
            self.consecutive_active_frames = self.consecutive_active_frames.saturating_add(1);
            true
        }
    }

    pub fn last_rms(&self) -> f32 {
        self.last_rms
    }

    pub fn consecutive_silent_frames(&self) -> u32 {
        self.consecutive_silent_frames
    }

    /// Returns `true` when sustained all-zero buffers indicate a likely TCC silent tap.
    pub fn is_suspected_all_zero_stall(&self, frame_ms: u8) -> bool {
        let frames_for_3s = (3_000u32 / u32::from(frame_ms.max(1))).max(60);
        self.last_rms == 0.0 && self.consecutive_silent_frames >= frames_for_3s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_sustained_all_zero_stall_and_resets_on_signal() {
        let mut det = RmsSilenceDetector::default();
        let zeros = vec![0.0f32; 480];
        for _ in 0..600 {
            assert!(!det.observe(&zeros));
        }
        assert!(det.is_suspected_all_zero_stall(5));

        let tone = vec![0.1f32; 480];
        assert!(det.observe(&tone));
        assert!(!det.is_suspected_all_zero_stall(5));
        assert!(det.last_rms() > 0.05);
    }
}
