//! One track as the audio engine hands it to rodio: a decoded source wrapped
//! with an optional fade-in, a fade-out that can be requested later, and a
//! tiny shared control block. The engine uses the control block to learn when
//! a pre-queued track has actually started (gapless) and to cancel one that
//! hasn't started yet, without touching the audio thread directly.

use rodio::source::SeekError;
use rodio::Source;
use std::f32::consts::FRAC_PI_2;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

const QUEUED: u8 = 0;
const STARTED: u8 = 1;
const CANCELLED: u8 = 2;

/// Shared between the engine thread and the audio output thread.
pub(crate) struct TrackCtl {
    state: AtomicU8,
    /// Requested fade-out length in milliseconds; 0 = none yet.
    fade_out_ms: AtomicU32,
}

impl TrackCtl {
    pub(crate) fn new() -> Arc<TrackCtl> {
        Arc::new(TrackCtl { state: AtomicU8::new(QUEUED), fade_out_ms: AtomicU32::new(0) })
    }

    /// True once the output has pulled the first sample of this track.
    pub(crate) fn started(&self) -> bool {
        self.state.load(Ordering::Acquire) == STARTED
    }

    /// Cancel a track that hasn't started yet: it will then end without
    /// producing a single sample. Returns false if it had already started.
    pub(crate) fn cancel(&self) -> bool {
        match self.state.compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => true,
            Err(s) => s == CANCELLED,
        }
    }

    /// Fade this track out over `len` from wherever it is now, then end it.
    pub(crate) fn fade_out(&self, len: Duration) {
        let ms = len.as_millis().clamp(1, u32::MAX as u128) as u32;
        self.fade_out_ms.store(ms, Ordering::Release);
    }
}

/// Equal-power fade curves, so a crossfade doesn't dip in loudness halfway.
pub(crate) fn fade_in_gain(t: f32) -> f32 {
    (t.clamp(0.0, 1.0) * FRAC_PI_2).sin()
}

pub(crate) fn fade_out_gain(t: f32) -> f32 {
    (t.clamp(0.0, 1.0) * FRAC_PI_2).cos()
}

pub(crate) struct Track<S> {
    inner: S,
    ctl: Arc<TrackCtl>,
    begun: bool,
    /// Samples produced so far (all channels).
    played: u64,
    /// Fade-in length in samples (0 = none).
    fade_in: u64,
    /// (sample where the fade-out began, its length in samples).
    fade_out: Option<(u64, u64)>,
}

impl<S> Track<S>
where
    S: Source<Item = f32>,
{
    pub(crate) fn new(inner: S, ctl: Arc<TrackCtl>, fade_in: Duration) -> Track<S> {
        let fade_in = samples_for(fade_in, inner.sample_rate(), inner.channels());
        Track { inner, ctl, begun: false, played: 0, fade_in, fade_out: None }
    }
}

/// Number of samples (all channels) in `d`, always a whole number of frames.
fn samples_for(d: Duration, rate: u32, channels: u16) -> u64 {
    let frames = (d.as_secs_f64() * rate as f64).round() as u64;
    frames * channels.max(1) as u64
}

impl<S> Iterator for Track<S>
where
    S: Source<Item = f32>,
{
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        if !self.begun {
            if self.ctl.state.compare_exchange(QUEUED, STARTED, Ordering::AcqRel, Ordering::Acquire)
                == Err(CANCELLED)
            {
                return None;
            }
            self.begun = true;
        }
        let channels = self.inner.channels().max(1) as u64;
        // Only look for a fade-out request on frame boundaries, so the track
        // always ends on a whole frame.
        if self.fade_out.is_none() && self.played.is_multiple_of(channels) {
            let ms = self.ctl.fade_out_ms.load(Ordering::Acquire);
            if ms > 0 {
                let len = samples_for(Duration::from_millis(ms as u64), self.inner.sample_rate(), channels as u16);
                self.fade_out = Some((self.played, len.max(channels)));
            }
        }
        let mut gain = 1.0;
        if let Some((start, len)) = self.fade_out {
            let done = self.played - start;
            if done >= len {
                return None;
            }
            gain *= fade_out_gain(done as f32 / len as f32);
        }
        let sample = self.inner.next()?;
        if self.played < self.fade_in {
            gain *= fade_in_gain(self.played as f32 / self.fade_in as f32);
        }
        self.played += 1;
        Some(sample * gain)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, self.inner.size_hint().1)
    }
}

impl<S> Source for Track<S>
where
    S: Source<Item = f32>,
{
    fn current_frame_len(&self) -> Option<usize> {
        let inner = self.inner.current_frame_len();
        match self.fade_out {
            Some((start, len)) => {
                let left = (start + len).saturating_sub(self.played) as usize;
                Some(inner.map_or(left, |n| n.min(left)))
            }
            None => inner,
        }
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    fn ones(channels: u16, rate: u32, frames: usize) -> SamplesBuffer<f32> {
        SamplesBuffer::new(channels, rate, vec![1.0f32; frames * channels as usize])
    }

    #[test]
    fn plays_unchanged_without_fades() {
        let ctl = TrackCtl::new();
        let t = Track::new(ones(2, 100, 50), ctl.clone(), Duration::ZERO);
        let out: Vec<f32> = t.collect();
        assert_eq!(out.len(), 100);
        assert!(out.iter().all(|s| *s == 1.0));
        assert!(ctl.started());
        assert!(!ctl.cancel(), "a started track can't be cancelled");
    }

    #[test]
    fn cancelled_track_produces_nothing() {
        let ctl = TrackCtl::new();
        let t = Track::new(ones(2, 100, 50), ctl.clone(), Duration::ZERO);
        assert!(ctl.cancel());
        assert_eq!(t.count(), 0);
        assert!(!ctl.started());
    }

    #[test]
    fn fade_in_ramps_up_from_silence() {
        // 1 s fade at 100 Hz mono = 100 samples.
        let t = Track::new(ones(1, 100, 300), TrackCtl::new(), Duration::from_secs(1));
        let out: Vec<f32> = t.collect();
        assert_eq!(out.len(), 300);
        assert_eq!(out[0], 0.0);
        assert!(out[50] > out[25] && out[25] > out[1]);
        assert!(out[..100].iter().all(|s| *s < 1.0));
        assert!(out[100..].iter().all(|s| *s == 1.0));
    }

    #[test]
    fn fade_out_ends_the_track_early_on_a_frame_boundary() {
        let ctl = TrackCtl::new();
        let mut t = Track::new(ones(2, 100, 1000), ctl.clone(), Duration::ZERO);
        // Play 10 frames, then ask for a 0.5 s (50 frame) fade-out.
        for _ in 0..20 {
            assert_eq!(t.next(), Some(1.0));
        }
        ctl.fade_out(Duration::from_millis(500));
        let rest: Vec<f32> = t.collect();
        assert_eq!(rest.len(), 100, "50 frames × 2 channels, then the track ends");
        assert_eq!(rest[0], 1.0);
        assert!(rest.windows(2).all(|w| w[1] <= w[0]), "gain only goes down");
        assert!(rest[99] < 0.05);
    }

    #[test]
    fn crossfade_curves_keep_power_constant() {
        for i in 0..=10 {
            let t = i as f32 / 10.0;
            let p = fade_in_gain(t).powi(2) + fade_out_gain(t).powi(2);
            assert!((p - 1.0).abs() < 1e-5);
        }
    }
}
