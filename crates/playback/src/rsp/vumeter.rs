//! VU metering and the software volume curve.
//!
//! [`RunningMeter`] tracks per-channel peaks on the playback path and
//! publishes a `VUEvent` for every 50 ms of audio, at the time it is heard;
//! [`cubic_gain`] is the perceptual volume curve used everywhere software
//! volume is applied.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use api_models::state::StateChangeEvent;
use log::warn;
use symphonia::core::audio::conv::IntoSample;
use tokio::sync::broadcast::Sender;

const LEVELS_PER_SECOND: usize = 20;

/// Cubic perceptual volume curve: `gain = (vol/100)^3`. vol=100 → 1.0 (unity).
#[inline]
pub fn cubic_gain(volume: u8) -> f32 {
    let v = f32::from(volume.min(100)) / 100.0;
    v * v * v
}

/// Volume factor for the meter: half of the [`cubic_gain`] attenuation in dB
/// (`(vol/100)^1.5`). The full curve puts 50 % volume at -18 dB, nearly the
/// whole ~23 dB range of a VU scale, leaving the needles parked at the left
/// stop at normal listening levels. Half keeps them moving there while
/// turning the volume down still clearly lowers the meter.
#[inline]
fn meter_gain(volume: u8) -> f32 {
    cubic_gain(volume).sqrt()
}

/// What a meter needs to run. When VU metering is disabled the caller should
/// simply not create a `VUMeter` at all (use `Option<VUMeter>`).
#[derive(Clone)]
pub struct VUMeter {
    /// Volume level (0-100) applied through [`meter_gain`], so the meter
    /// follows the volume the listener hears. With software volume this
    /// mirrors the gain actually applied; with a hardware mixer (ALSA,
    /// `PipeWire`) the attenuation happens after the DAC where we cannot see
    /// it, so the same curve stands in for it. `None` (no volume control)
    /// meters the source.
    volume: Option<Arc<AtomicU8>>,
    /// Channel to send VU events to the frontend.
    changes_tx: Sender<StateChangeEvent>,
}

impl VUMeter {
    pub(crate) const fn new(volume: Option<Arc<AtomicU8>>, changes_tx: Sender<StateChangeEvent>) -> Self {
        Self { volume, changes_tx }
    }

    /// Starts metering for an output with this sample rate.
    pub(crate) fn start(self, rate: u32) -> RunningMeter {
        let (levels, queue) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_flag = stopped.clone();
        let spawned = std::thread::Builder::new()
            .name("vu_meter".to_string())
            .spawn(move || self.send_when_audible(&queue, &stopped_flag));
        if let Err(e) = spawned {
            warn!("VU meter thread could not be started: {e}");
        }
        RunningMeter::new(rate, levels, stopped)
    }

    /// Sends each level when its audio is heard. The volume is applied here
    /// and not when measuring, because a volume change is heard at once and
    /// not after the audio already buffered. Ends when the meter is dropped,
    /// the levels still waiting are discarded then.
    fn send_when_audible(&self, queue: &mpsc::Receiver<Level>, stopped: &AtomicBool) {
        for level in queue {
            std::thread::sleep(level.audible_at.saturating_duration_since(Instant::now()));
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            let gain = self.volume.as_ref().map_or(1.0, |v| meter_gain(v.load(Ordering::Relaxed)));
            _ = self.changes_tx.send(StateChangeEvent::VUEvent(
                to_event_level(level.left * gain),
                to_event_level(level.right * gain),
            ));
        }
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn to_event_level(peak: f32) -> u8 {
    (peak * 255.0).min(255.0) as u8
}

/// The peak levels of 50 ms of audio, before the volume.
struct Level {
    audible_at: Instant,
    left: f32,
    right: f32,
}

/// Meters the audio written to one output. The audio waits in the ring buffer
/// and the device buffer for a second or more, so the levels are queued until
/// it is heard.
pub struct RunningMeter {
    rate: u32,
    /// When the next sample is heard.
    audible_at: Instant,
    /// Frames in the current level so far.
    frames: usize,
    /// Current maximum absolute sample value (left channel).
    current_max_l: f32,
    /// Current maximum absolute sample value (right channel).
    current_max_r: f32,
    levels: mpsc::Sender<Level>,
    stopped: Arc<AtomicBool>,
}

impl RunningMeter {
    fn new(rate: u32, levels: mpsc::Sender<Level>, stopped: Arc<AtomicBool>) -> Self {
        Self {
            rate: rate.max(1),
            audible_at: Instant::now(),
            frames: 0,
            current_max_l: 0.0,
            current_max_r: 0.0,
            levels,
            stopped,
        }
    }

    /// Sets when the samples of the next [`Self::measure`] are heard.
    pub(crate) const fn set_audible_at(&mut self, audible_at: Instant) {
        self.audible_at = audible_at;
    }

    /// Measures a slice of interleaved samples and queues the levels.
    pub(crate) fn measure(&mut self, channels: usize, samples: &[impl IntoSample<f32> + Copy]) {
        let channels = channels.max(1);
        let level_frames = (self.rate as usize / LEVELS_PER_SECOND).max(1);
        let mut rest = samples;
        while !rest.is_empty() {
            let (part, after) = rest.split_at(rest.len().min((level_frames - self.frames) * channels));
            rest = after;
            for frame in part.chunks_exact(channels) {
                let left: f32 = frame[0].into_sample();
                let right: f32 = frame.get(1).map_or(left, |&s| s.into_sample());
                self.current_max_l = self.current_max_l.max(left.abs());
                self.current_max_r = self.current_max_r.max(right.abs());
            }
            self.frames += part.len().div_ceil(channels);
            self.audible_at += self.duration(part.len().div_ceil(channels));
            if self.frames >= level_frames {
                self.queue_level();
            }
        }
    }

    fn queue_level(&mut self) {
        let level = Level {
            audible_at: self.audible_at.checked_sub(self.duration(self.frames)).unwrap_or(self.audible_at),
            left: self.current_max_l,
            right: self.current_max_r,
        };
        _ = self.levels.send(level);
        self.frames = 0;
        self.current_max_l = 0.0;
        self.current_max_r = 0.0;
    }

    fn duration(&self, frames: usize) -> Duration {
        Duration::from_micros(frames as u64 * 1_000_000 / u64::from(self.rate))
    }
}

impl Drop for RunningMeter {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 1000;

    fn levels(meter: RunningMeter, queue: &mpsc::Receiver<Level>, start: Instant) -> Vec<(u128, f32, f32)> {
        drop(meter);
        queue
            .iter()
            .map(|l| ((l.audible_at - start).as_millis(), l.left, l.right))
            .collect()
    }

    #[test]
    fn levels_carry_the_time_they_are_heard() {
        let (tx, rx) = mpsc::channel();
        let mut meter = RunningMeter::new(RATE, tx, Arc::default());
        let start = Instant::now();
        // 120 ms of stereo in packets of 80 and 40 ms, a peak at 60 ms
        let mut samples = vec![0.0_f32; 240];
        samples[120] = -1.0;
        samples[121] = 0.5;
        meter.set_audible_at(start + Duration::from_secs(1));
        meter.measure(2, &samples[..160]);
        meter.set_audible_at(start + Duration::from_millis(1080));
        meter.measure(2, &samples[160..]);
        assert_eq!(levels(meter, &rx, start), [(1000, 0.0, 0.0), (1050, 1.0, 0.5)]);
    }

    #[test]
    fn mono_moves_both_sides() {
        let (tx, rx) = mpsc::channel();
        let mut meter = RunningMeter::new(RATE, tx, Arc::default());
        let start = Instant::now();
        meter.set_audible_at(start);
        meter.measure(1, &[1.0_f32; 50]);
        assert_eq!(levels(meter, &rx, start), [(0, 1.0, 1.0)]);
    }

    #[test]
    fn levels_wait_for_their_audio_and_are_dropped_with_the_output() {
        let (changes_tx, mut changes) = tokio::sync::broadcast::channel(8);
        let volume = Arc::new(AtomicU8::new(100));
        let mut meter = VUMeter::new(Some(volume.clone()), changes_tx).start(RATE);
        let start = Instant::now();
        meter.set_audible_at(start + Duration::from_millis(100));
        meter.measure(1, &[1.0_f32; 50]);
        meter.set_audible_at(start + Duration::from_millis(400));
        meter.measure(1, &[1.0_f32; 50]);
        // Heard at the new volume although measured before the change
        volume.store(25, Ordering::Relaxed);

        assert_eq!(changes.blocking_recv(), Ok(StateChangeEvent::VUEvent(31, 31)));
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_millis(100) && waited < Duration::from_millis(400),
            "{waited:?}"
        );
        drop(meter);
        // The thread ends without sending the second level, which closes the channel.
        assert_eq!(changes.blocking_recv(), Err(tokio::sync::broadcast::error::RecvError::Closed));
    }
}
