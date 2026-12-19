//! Audio file decoding for the player.
//!
//! rodio 0.20's own `Decoder::new` hides the file's length from symphonia,
//! and symphonia's MP4/M4A reader needs that length. The result is a
//! `SeekError`, which rodio turns into a panic ("Seek errors should not occur
//! during initialization"), so every .m4a (which is every YouTube download)
//! crashed the app. Here we hand symphonia the `File` itself, which reports
//! its length, and we turn every failure into an `Err` instead of a panic.

use rodio::source::SeekError as RodioSeekError;
use rodio::Source;
use std::fmt;
use std::fs::File;
use std::path::Path;
use std::time::Duration;
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::{Error, SeekErrorKind};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

/// More consecutive bad packets than this ends the track.
const MAX_DECODE_ERRORS: usize = 3;

#[derive(Debug)]
pub struct OpenError(String);

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OpenError {}

/// A decoded audio file, playable by a rodio `Sink`.
pub struct FileSource {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    spec: SignalSpec,
    buffer: Vec<i16>,
    pos: usize,
    total: Option<Duration>,
    done: bool,
}

impl FileSource {
    pub fn open(path: &Path) -> Result<FileSource, OpenError> {
        let file = File::open(path).map_err(|e| OpenError(e.to_string()))?;
        // `File` tells symphonia its length, which the MP4 reader needs.
        let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
            .map_err(|e| OpenError(describe(&e)))?;
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| OpenError("no audio track in this file".into()))?;
        let track_id = track.id;
        let total = match (track.codec_params.time_base, track.codec_params.n_frames) {
            // Fragmented MP4 (YouTube) reports 0 frames: that means "unknown".
            (Some(tb), Some(n)) if n > 0 => Some(to_duration(tb.calc_time(n))),
            _ => None,
        };
        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|e| OpenError(describe(&e)))?;
        let mut src = FileSource {
            format,
            decoder,
            track_id,
            spec: SignalSpec::new(44_100, symphonia::core::audio::Channels::FRONT_LEFT | symphonia::core::audio::Channels::FRONT_RIGHT),
            buffer: Vec::new(),
            pos: 0,
            total,
            done: false,
        };
        // Decode the first packet now so the channel count and sample rate
        // are known before the sink asks, and a broken file fails here.
        if !src.refill() {
            return Err(OpenError("couldn't decode any audio from this file".into()));
        }
        Ok(src)
    }

    fn finish(&mut self) {
        self.done = true;
        self.buffer.clear();
        self.pos = 0;
    }

    /// Decode the next packet of our track into `buffer`. False at the end.
    fn refill(&mut self) -> bool {
        let mut errors = 0;
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(Error::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                // End of file, or a read error: either way the track is over.
                Err(_) => {
                    self.done = true;
                    return false;
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    if decoded.frames() == 0 || spec.channels.count() == 0 {
                        continue;
                    }
                    let mut buf = SampleBuffer::<i16>::new(decoded.capacity() as u64, spec);
                    buf.copy_interleaved_ref(decoded);
                    self.spec = spec;
                    self.buffer.clear();
                    self.buffer.extend_from_slice(buf.samples());
                    self.pos = 0;
                    return true;
                }
                Err(Error::DecodeError(_)) => {
                    errors += 1;
                    if errors > MAX_DECODE_ERRORS {
                        self.done = true;
                        return false;
                    }
                }
                Err(Error::ResetRequired) => self.decoder.reset(),
                Err(_) => {
                    self.done = true;
                    return false;
                }
            }
        }
    }
}

impl Iterator for FileSource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        if self.pos >= self.buffer.len() && (self.done || !self.refill()) {
            return None;
        }
        let s = self.buffer.get(self.pos).copied();
        self.pos += 1;
        s
    }
}

impl Source for FileSource {
    fn current_frame_len(&self) -> Option<usize> {
        Some(self.buffer.len().saturating_sub(self.pos))
    }

    fn channels(&self) -> u16 {
        self.spec.channels.count().max(1) as u16
    }

    fn sample_rate(&self) -> u32 {
        self.spec.rate.max(1)
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), RodioSeekError> {
        // Keep the next sample on the left channel after the jump.
        let ch = self.channels() as usize;
        let skip = (ch - self.pos % ch) % ch;
        for _ in 0..skip {
            self.next();
        }
        let mut secs = pos.as_secs_f64();
        if let Some(t) = self.total {
            // Some readers can only seek to just before the end.
            secs = secs.min((t.as_secs_f64() - 0.01).max(0.0));
        }
        let res = self
            .format
            .seek(SeekMode::Accurate, SeekTo::Time { time: Time::from(secs), track_id: Some(self.track_id) });
        let seeked = match res {
            Ok(s) => s,
            // Past the end: the song is simply over.
            Err(Error::SeekError(SeekErrorKind::OutOfRange)) => {
                self.finish();
                return Ok(());
            }
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                self.finish();
                return Ok(());
            }
            Err(e) => return Err(RodioSeekError::Other(Box::new(OpenError(describe(&e))))),
        };
        self.decoder.reset();
        self.done = false;
        self.buffer.clear();
        self.pos = 0;
        // The reader lands on a packet boundary at or before the target;
        // drop samples up to the exact spot.
        let ch = self.channels() as usize;
        let mut skip = seeked.required_ts.saturating_sub(seeked.actual_ts) as usize * ch;
        while self.refill() {
            if skip < self.buffer.len() {
                self.pos = skip;
                break;
            }
            skip -= self.buffer.len();
        }
        Ok(())
    }
}

fn to_duration(t: Time) -> Duration {
    Duration::from_secs(t.seconds) + Duration::from_secs_f64(t.frac.clamp(0.0, 0.999_999_999))
}

fn describe(e: &Error) -> String {
    match e {
        Error::Unsupported(_) => "this audio format isn't supported".into(),
        other => other.to_string(),
    }
}
