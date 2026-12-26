use crate::error::{Result, VoxError};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    panic::{self, AssertUnwindSafe},
    path::PathBuf,
    sync::LazyLock,
};
use symphonia::{
    core::{
        audio::{Channels, Position},
        codecs::{
            audio::{
                AudioCodecParameters, AudioDecoder as SymphoniaDecoder,
                AudioDecoderOptions,
                well_known::{CODEC_ID_AAC, CODEC_ID_MP3, CODEC_ID_OPUS, CODEC_ID_VORBIS},
            },
            registry::CodecRegistry,
        },
        errors::Error as SymphoniaErr,
        formats::{
            FormatOptions, FormatReader, SeekMode, SeekTo, SeekedTo, TrackType, probe::Hint,
        },
        io::MediaSourceStream,
        meta::{MetadataOptions, RawValue, StandardTag},
        units::{Duration as UnitsDuration, Time, TimeBase, Timestamp},
    },
    default::{get_probe, register_enabled_codecs},
};

#[cfg(feature = "opus")]
use symphonia_adapter_libopus::OpusDecoder;

static CODEC_REGISTRY: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut registry = CodecRegistry::new();
    register_enabled_codecs(&mut registry);
    #[cfg(feature = "opus")]
    {
        registry.register_audio_decoder::<OpusDecoder>();
    }
    registry
});

/// libopus needs an explicit channel layout when the container omits one;
/// Symphonia leaves `channels` as `None` for headerless Opus streams.
fn opus_params(audio_params: &AudioCodecParameters) -> AudioCodecParameters {
    let mut params = audio_params.clone();
    if audio_params.codec == CODEC_ID_OPUS && audio_params.channels.is_none() {
        params.channels = Some(Channels::Positioned(
            Position::FRONT_LEFT | Position::FRONT_RIGHT,
        ));
    }
    params
}

const MAX_PROBE_PACKETS: usize = 10;
/// Allowed maximum number of consecutive transient IO errors before giving up.
/// A successful read resets the count.
const MAX_IO_RETRIES: u32 = 3;
/// Unbroken run of undecodable packets tolerated mid-stream before treating it
/// as the end (~0.85s at 44.1 kHz). Resets on a good packet; only applies once
/// playback has begun — a broken intro is skipped without limit.
const MAX_CORRUPT_PACKETS: u32 = 32;

/// Lossy codecs start decoding this far before a seek target so they have
/// reconverged by the time it is reached: Opus needs 80 ms (RFC 7845 §4.5),
/// Vorbis a long MDCT window, and MP3 its bit reservoir.
const SEEK_PREROLL_MS: u64 = 80;
/// How far past the requested point a coarse seek may land and still count: just
/// enough for containers with millisecond timestamps.
const SEEK_OVERSHOOT_SECS: f64 = 0.002;
/// Some readers land *after* the target (matroska skips to the next cue, often
/// seconds later). Ask again from this much earlier, then decode forward.
const SEEK_BACKOFF_SECS: [f64; 5] = [0.0, 1.0, 4.0, 16.0, 64.0];
/// Encoder delay and valid length, in frames, for streams whose demuxer leaves
/// them untrimmed. Symphonia 0.6 trims MP3/Ogg/Opus itself but not AAC in MP4,
/// whose priming (1024–2112 frames) and padding would otherwise put a ~50 ms
/// gap between gapless tracks.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Trim {
    /// Priming frames at the start of the decoded stream.
    start: u64,
    /// Real audio frames following the priming; anything after is padding.
    valid: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct AudioInfo {
    pub sample_rate: u32,
    pub channels: usize,
    /// Per-channel (left, right) weights for folding down to stereo; see
    /// [`stereo_fold`].
    pub fold: Vec<[f32; 2]>,
    n_frames: Option<u64>,
    pub replaygain: ReplayGainInfo,
}

/// Which ReplayGain tags, if any, the engine applies during playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayGainMode {
    /// Apply no gain; play at unity.
    #[default]
    Off,
    /// Apply per-track ReplayGain tags.
    Track,
    /// Apply per-album ReplayGain tags.
    Album,
}

/// ReplayGain values parsed from a track's metadata.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReplayGainInfo {
    track_gain_db: Option<f32>,
    track_peak: Option<f32>,
    album_gain_db: Option<f32>,
    album_peak: Option<f32>,
}

impl ReplayGainInfo {
    /// Linear gain for `mode`, falling back to the other scope's tags and clamped
    /// against the peak so amplification can't clip. 1.0 when untagged.
    pub fn linear_gain(&self, mode: ReplayGainMode) -> f32 {
        let (gain_db, peak) = match mode {
            ReplayGainMode::Off => return 1.0,
            ReplayGainMode::Track => (
                self.track_gain_db.or(self.album_gain_db),
                self.track_peak.or(self.album_peak),
            ),
            ReplayGainMode::Album => (
                self.album_gain_db.or(self.track_gain_db),
                self.album_peak.or(self.track_peak),
            ),
        };
        let Some(db) = gain_db else { return 1.0 };
        let gain = 10f32.powf(db / 20.0);
        // Lossy tracks often peak a little over 1.0. Far over is a bogus tag (some
        // tools write 16-bit scale) that would mute the track.
        match peak.filter(|p| *p > 0.0 && *p <= 10.0) {
            Some(peak) => gain.min(1.0 / peak),
            None => gain,
        }
    }
}

pub(crate) struct VoxDecoder {
    path: String,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn SymphoniaDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    sample_buf: Vec<f32>,
    io_retries: u32,
    corrupt_packets: u32,
    /// Has any packet decoded yet? Separates a graceful tail-failure from a file
    /// that never decoded at all (fatal).
    decoded_any: bool,
    /// Reported duration is an estimate (headerless MP3) a scan should refine.
    duration_estimated: bool,
    /// Per-channel frames handed out so far. On a seek-free playthrough this is
    /// the renderable length, used to reconcile the reported duration at the end.
    frames_emitted: u64,
    seek_preroll_frames: u64,
    seek_mode: SeekMode,
    trim: Option<Trim>,
    /// Decoded-stream frame index of the last decoded block's first kept frame.
    block_start: u64,
    /// Offset into `sample_buf` of audio a seek decoded but hasn't handed out.
    held: Option<usize>,
    pub info: AudioInfo,
}

enum Recovery {
    Retry,
    Eof,
}

/// Run `f`, turning a panic (symphonia on a malformed file) into an error.
pub(crate) fn caught<R>(f: impl FnOnce() -> Result<R>) -> Result<R> {
    panic::catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(VoxError::Decoder("decoder panicked".into())))
}

impl VoxDecoder {
    pub fn open(path: &str) -> Result<Self> {
        caught(|| Self::open_inner(path))
    }

    fn open_inner(path: &str) -> Result<Self> {
        let mut format = open_format_reader(path)
            .map_err(|e| VoxError::Decoder(format!("Format reader error: {}", e)))?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| VoxError::Decoder("no audio track".into()))?;

        // Track-level timing lives on the Track in 0.6, not in codec params.
        let track_id = track.id;
        let n_frames = track.num_frames;
        let time_base = track.time_base;
        let track_duration = track.duration;
        // A LAME/Xing header is what gives an MP3 its encoder delay, and it also
        // carries the exact frame count. Without one the duration is a bitrate
        // estimate. (A Xing header without LAME, or VBRI, just costs a needless
        // scan.)
        let encoder_delay_known = track.delay.is_some();

        let audio_params = track
            .codec_params
            .as_ref()
            .and_then(|cp| cp.audio())
            .ok_or_else(|| VoxError::Decoder("no audio codec params".into()))?;

        let metadata_sample_rate = audio_params.sample_rate;
        let metadata_channels = audio_params.channels.clone();

        let decoder_params = opus_params(audio_params);

        let mut decoder = CODEC_REGISTRY
            .make_audio_decoder(&decoder_params, &AudioDecoderOptions::default())
            .map_err(|e| VoxError::Decoder(e.to_string()))?;

        let (sample_rate, layout) =
            if let (Some(sr), Some(ch)) = (metadata_sample_rate, metadata_channels) {
                (sr, ch)
            } else {
                let mut found_spec = None;

                for _ in 0..MAX_PROBE_PACKETS {
                    let packet = match format.next_packet() {
                        Ok(Some(p)) => p,
                        _ => break,
                    };

                    if packet.track_id != track_id {
                        continue;
                    }

                    match decoder.decode(&packet) {
                        Ok(d) => {
                            let spec = d.spec();
                            found_spec = Some((spec.rate(), spec.channels().clone()));
                            break;
                        }
                        Err(SymphoniaErr::DecodeError(_)) => continue,
                        Err(_) => break,
                    }
                }
                let _ = format.seek(
                    SeekMode::Coarse,
                    SeekTo::Time {
                        time: Time::ZERO,
                        track_id: Some(track_id),
                    },
                );
                decoder.reset();

                found_spec.ok_or_else(|| {
                    VoxError::Decoder("Could not determine sample_rate and/or channels".into())
                })?
            };
        let channels = layout.count();

        // Some containers omit the frame count; fall back to the timebase duration
        // so seek-clamping and duration reporting still work.
        let n_frames = n_frames.or_else(|| {
            let media = format.media_info();
            duration_secs(time_base, track_duration)
                .or_else(|| duration_secs(media.time_base, media.duration))
                .map(|secs| (secs * sample_rate as f64) as u64)
        });

        let (replaygain, itunsmpb) = read_tags(&mut *format, track_id);

        let trim = (decoder_params.codec == CODEC_ID_AAC)
            .then(|| {
                itunsmpb
                    .and_then(|v| parse_itunsmpb(&v))
                    .or_else(|| mp4_edit_trim(path, sample_rate))
            })
            .flatten()
            .filter(|t| t.valid > 0);
        let n_frames = trim.map(|t| t.valid).or(n_frames);

        let lossy = matches!(
            decoder_params.codec,
            CODEC_ID_OPUS | CODEC_ID_VORBIS | CODEC_ID_MP3 | CODEC_ID_AAC
        );
        let seek_preroll_frames = if lossy {
            sample_rate as u64 * SEEK_PREROLL_MS / 1000
        } else {
            0
        };

        // MP3 has no timestamps. A coarse seek guesses one from the byte position,
        // well off in a VBR file; walking the frame headers instead is exact and
        // takes ~10 ms for an hour of audio (plus reading the file, if uncached).
        let seek_mode = if decoder_params.codec == CODEC_ID_MP3 {
            SeekMode::Accurate
        } else {
            SeekMode::Coarse
        };

        let duration_estimated = decoder_params.codec == CODEC_ID_MP3 && !encoder_delay_known;

        Ok(VoxDecoder {
            path: path.to_string(),
            format,
            decoder,
            track_id,
            time_base,
            sample_buf: Vec::new(),
            io_retries: 0,
            corrupt_packets: 0,
            decoded_any: false,
            duration_estimated,
            frames_emitted: 0,
            seek_preroll_frames,
            seek_mode,
            trim,
            block_start: 0,
            held: None,
            info: AudioInfo {
                sample_rate,
                channels,
                fold: stereo_fold(&layout),
                n_frames,
                replaygain,
            },
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn playable_duration(&self) -> Option<f64> {
        let frames = self.info.n_frames?;
        Some(frames as f64 / self.info.sample_rate as f64)
    }

    /// Whether the reported duration is an estimate a scan should refine.
    pub(crate) fn duration_estimated(&self) -> bool {
        self.duration_estimated
    }

    /// Per-channel frames decoded so far. Equals the renderable length only on a
    /// seek-free playthrough (a seek re-decodes/skips without resetting the tally).
    pub(crate) fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }

    /// Classify a symphonia error: end-of-stream, retry, or fatal. Only IO retries
    /// exhaust to a fatal error; decode failures never do.
    fn recover(&mut self, e: SymphoniaErr) -> Result<Recovery> {
        match e {
            SymphoniaErr::IoError(ref io) if io.kind() == io::ErrorKind::UnexpectedEof => {
                Ok(Recovery::Eof)
            }
            SymphoniaErr::IoError(_) => {
                self.io_retries += 1;
                if self.io_retries > MAX_IO_RETRIES {
                    return Err(VoxError::Decoder(format!("io retries exhausted: {e}")));
                }
                Ok(Recovery::Retry)
            }
            SymphoniaErr::DecodeError(_) => {
                // No audio yet: still hunting for the first good frame, so skip a
                // broken intro (re-encodes can leave a long reservoir-corrupt
                // preamble) without limit. The budget detects the end of a
                // *playing* stream, not a bad start.
                if !self.decoded_any {
                    return Ok(Recovery::Retry);
                }
                self.corrupt_packets += 1;
                if self.corrupt_packets > MAX_CORRUPT_PACKETS {
                    // A sustained run after playback = the stream's true end.
                    return Ok(Recovery::Eof);
                }
                Ok(Recovery::Retry)
            }
            SymphoniaErr::ResetRequired => {
                self.decoder.reset();
                Ok(Recovery::Retry)
            }
            e => Err(VoxError::Decoder(e.to_string())),
        }
    }

    /// Decode the next packet of the track. The slice is mutable so the caller
    /// can apply gain in place; it's overwritten by the next call.
    pub fn next_packet(&mut self) -> Result<Option<&mut [f32]>> {
        let lo = match self.held.take() {
            Some(lo) => Some(lo),
            None => self.decode_next()?,
        };
        Ok(lo.map(|lo| &mut self.sample_buf[lo..]))
    }

    /// Decode the next block into `sample_buf`, returning the offset its audio
    /// starts at, or `None` at the end of the stream.
    fn decode_next(&mut self) -> Result<Option<usize>> {
        loop {
            let mut packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(e) => match self.recover(e)? {
                    Recovery::Eof => break,
                    Recovery::Retry => continue,
                },
            };

            if packet.track_id != self.track_id {
                continue;
            }
            let pts = packet.pts;
            if self.duration_estimated {
                // The reader trims to its own estimate of the length, which would
                // end playback early whenever that guess is short.
                packet.trim_end = UnitsDuration::ZERO;
            }

            let decoded = match self.decoder.decode(&packet) {
                Ok(d) => d,
                Err(e) => match self.recover(e)? {
                    Recovery::Eof => break,
                    Recovery::Retry => continue,
                },
            };

            if decoded.frames() == 0 {
                continue;
            }

            decoded.copy_to_vec_interleaved::<f32>(&mut self.sample_buf);

            // Progress: reset the recovery budgets so tolerance is per corrupt
            // *run*, not per track.
            self.io_retries = 0;
            self.corrupt_packets = 0;
            self.decoded_any = true;

            let ch = self.info.channels.max(1);
            let first = self.ts_frames(pts);
            let mut lo = 0;
            if let Some(t) = self.trim {
                // Trim by absolute position, so it holds after a seek too.
                let frames = (self.sample_buf.len() / ch) as u64;
                let start = t.start.saturating_sub(first).min(frames) as usize;
                let end = t.start.saturating_add(t.valid).saturating_sub(first).min(frames) as usize;
                if end <= start {
                    continue; // all priming or all padding
                }
                self.sample_buf.truncate(end * ch);
                lo = start * ch;
            }
            self.block_start = first + (lo / ch) as u64;
            self.frames_emitted += ((self.sample_buf.len() - lo) / ch) as u64;
            return Ok(Some(lo));
        }

        // End of stream: nothing decoded means no usable audio, not a normal end.
        if self.decoded_any {
            Ok(None)
        } else {
            Err(VoxError::Decoder("no decodable audio in stream".into()))
        }
    }

    /// Seek to `secs`, returning the exact position of the next audio handed out
    /// (the target itself, or the end of the stream if that comes first), or
    /// `None` if `cancel` interrupted it — the decoder must then be sought again.
    ///
    /// Lands at or before the target and decodes forward to the exact frame,
    /// which also absorbs codec warm-up. Containers vary in what they support, so:
    /// 1. coarse seek from the current position (the fast path), asking for an
    ///    earlier point if the reader overshoots;
    /// 2. reopen and try again from byte 0, so a backward target becomes a forward
    ///    scan (cue-less matroska only indexes clusters it has already read);
    /// 3. reopen and decode from the start, which works for anything.
    pub fn seek(&mut self, secs: f64, cancel: &dyn Fn() -> bool) -> Result<Option<f64>> {
        self.held = None;
        let rate = self.info.sample_rate as f64;
        // Container time still counts trimmed priming; playback time doesn't.
        let offset = self.trim.map_or(0, |t| t.start);
        let target = (secs * rate).round() as u64;
        let want = target.saturating_add(offset);

        // Inside the preroll the codec has to start from the beginning anyway.
        if target >= self.seek_preroll_frames {
            let start = (want - self.seek_preroll_frames) as f64 / rate;
            for reopen in [false, true] {
                if reopen {
                    self.reopen()?;
                }
                if self.seek_before(start)? {
                    let landed = self.decode_until(want, offset, cancel)?;
                    // Ran out before the target: past the end, or a reader that
                    // stays at EOF once it has hit it (MP4). A reopen tells.
                    if landed.is_none() || self.held.is_some() || reopen {
                        return Ok(landed);
                    }
                }
            }
        }

        // No `decoder.reset()`: a fresh decoder handles its own start-up.
        self.reopen()?;
        self.decode_until(want, offset, cancel)
    }

    /// Position the reader at or before `start` (container seconds). False if it
    /// can't be made to.
    fn seek_before(&mut self, start: f64) -> Result<bool> {
        for back in SEEK_BACKOFF_SECS {
            let at = (start - back).max(0.0);
            let time = Time::try_from_secs_f64(at)
                .ok_or_else(|| VoxError::Seek("invalid seek time".into()))?;
            let to = SeekTo::Time {
                time,
                track_id: Some(self.track_id),
            };
            if let Ok(s) = self.format.seek(self.seek_mode, to)
                && self.seeked_secs(s, at) <= start + SEEK_OVERSHOOT_SECS
            {
                self.decoder.reset();
                return Ok(true);
            }
            if at == 0.0 {
                break;
            }
        }
        Ok(false)
    }

    /// Decode and discard up to decoded-stream frame `want`, holding back the
    /// audio from there on for `next_packet`. See [`seek`](Self::seek).
    fn decode_until(
        &mut self,
        want: u64,
        offset: u64,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<f64>> {
        let rate = self.info.sample_rate as f64;
        let secs = |frame: u64| frame.saturating_sub(offset) as f64 / rate;
        let ch = self.info.channels.max(1);
        let mut end = None;
        while let Some(lo) = self.decode_next()? {
            let first = self.block_start;
            let frames = ((self.sample_buf.len() - lo) / ch) as u64;
            if first + frames > want {
                let skip = want.saturating_sub(first);
                self.held = Some(lo + skip as usize * ch);
                return Ok(Some(secs(first + skip)));
            }
            end = Some(first + frames);
            if cancel() {
                return Ok(None);
            }
        }
        Ok(Some(secs(end.unwrap_or(want))))
    }

    /// A timestamp as a frame index from the start of the decoded stream.
    fn ts_frames(&self, ts: Timestamp) -> u64 {
        match self.time_base {
            Some(tb) => tb.calc_time(ts).map_or(0, |t| {
                (t.as_secs_f64() * self.info.sample_rate as f64)
                    .round()
                    .max(0.0) as u64
            }),
            None => ts.get().max(0) as u64,
        }
    }

    /// Landed timestamp of a successful seek, in seconds. Falls back to the
    /// requested `secs` when the timebase can't convert the timestamp.
    fn seeked_secs(&self, seeked: SeekedTo, secs: f64) -> f64 {
        match self.time_base {
            Some(tb) => tb
                .calc_time(seeked.actual_ts)
                .map(|t| t.as_secs_f64())
                .unwrap_or(secs),
            None => seeked.actual_ts.get() as f64 / self.info.sample_rate as f64,
        }
    }

    fn reopen(&mut self) -> Result<()> {
        let format = open_format_reader(&self.path)
            .map_err(|e| VoxError::Seek(format!("Failed to reopen for seek: {e}")))?;

        let track = format
            .tracks()
            .iter()
            .find(|t| t.id == self.track_id)
            .ok_or_else(|| VoxError::Seek("track not found on reopen".into()))?;

        let audio_params = track
            .codec_params
            .as_ref()
            .and_then(|cp| cp.audio())
            .ok_or_else(|| VoxError::Seek("no audio params on reopen".into()))?;

        let decoder_params = opus_params(audio_params);

        let decoder = CODEC_REGISTRY
            .make_audio_decoder(&decoder_params, &AudioDecoderOptions::default())
            .map_err(|e| VoxError::Seek(e.to_string()))?;

        self.format = format;
        self.decoder = decoder;
        self.held = None;
        // Reading restarts from byte 0: tolerate a broken intro again and let a
        // genuinely empty stream surface as fatal (see `next_packet`).
        self.decoded_any = false;
        self.io_retries = 0;
        self.corrupt_packets = 0;

        Ok(())
    }
}

/// Convert a timebase-unit duration into seconds.
fn duration_secs(tb: Option<TimeBase>, dur: Option<UnitsDuration>) -> Option<f64> {
    tb?.calc_duration(dur?).map(|t| t.as_secs_f64())
}

/// Collect ReplayGain tags and any iTunes gapless info (`iTunSMPB`) from the
/// media-level and per-track metadata.
fn read_tags(format: &mut dyn FormatReader, track_id: u32) -> (ReplayGainInfo, Option<String>) {
    let mut rg = ReplayGainInfo::default();
    let mut itunsmpb = None;

    let mut metadata = format.metadata();
    let Some(revision) = metadata.skip_to_latest() else {
        return (rg, itunsmpb);
    };

    let track_tags = revision
        .per_track
        .iter()
        .filter(|t| t.track_id == track_id as u64)
        .flat_map(|t| t.metadata.tags.iter());

    for tag in revision.media.tags.iter().chain(track_tags) {
        match &tag.std {
            Some(StandardTag::ReplayGainTrackGain(v)) => rg.track_gain_db = parse_rg(v),
            Some(StandardTag::ReplayGainTrackPeak(v)) => rg.track_peak = parse_rg(v),
            Some(StandardTag::ReplayGainAlbumGain(v)) => rg.album_gain_db = parse_rg(v),
            Some(StandardTag::ReplayGainAlbumPeak(v)) => rg.album_peak = parse_rg(v),
            _ => {
                if tag.raw.key.to_ascii_lowercase().ends_with("itunsmpb")
                    && let RawValue::String(v) = &tag.raw.value
                {
                    itunsmpb = Some(v.to_string());
                }
            }
        }
    }
    (rg, itunsmpb)
}

/// Parse iTunes' `iTunSMPB` gapless tag: space-separated hex fields, the 2nd
/// being the priming frames, the 3rd padding, the 4th the real frame count.
fn parse_itunsmpb(value: &str) -> Option<Trim> {
    let fields: Vec<u64> = value
        .split_whitespace()
        .map(|f| u64::from_str_radix(f, 16).ok())
        .collect::<Option<_>>()?;
    let (&start, &valid) = (fields.get(1)?, fields.get(3)?);
    (start > 0 || valid > 0).then_some(Trim { start, valid })
}

/// Gapless trim from an MP4 edit list (what ffmpeg and modern encoders write):
/// the sound track's one non-empty edit starts at the priming offset and runs
/// for the real length. Several edits are a cut-up timeline rather than a gapless
/// trim; those play whole.
fn mp4_edit_trim(path: &str, sample_rate: u32) -> Option<Trim> {
    let moov = read_mp4_moov(path)?;
    let movie_scale = mp4_timescale(mp4_child(&moov, b"mvhd")?)?;
    for (kind, trak) in mp4_boxes(&moov) {
        let mdia = match kind {
            b"trak" => mp4_child(trak, b"mdia")?,
            _ => continue,
        };
        if mp4_child(mdia, b"hdlr").and_then(|h| h.get(8..12)) != Some(b"soun") {
            continue;
        }
        let media_scale = mp4_timescale(mp4_child(mdia, b"mdhd")?)?;
        let elst = mp4_child(mp4_child(trak, b"edts")?, b"elst")?;
        let version = *elst.first()?;
        let count = u32::from_be_bytes(elst.get(4..8)?.try_into().ok()?);
        let entry = if version == 1 { 20 } else { 12 };
        let mut trim = None;
        for i in 0..count as usize {
            let e = elst.get(8 + i * entry..8 + (i + 1) * entry)?;
            let (duration, media_time) = if version == 1 {
                (
                    u64::from_be_bytes(e[0..8].try_into().ok()?),
                    i64::from_be_bytes(e[8..16].try_into().ok()?),
                )
            } else {
                (
                    u32::from_be_bytes(e[0..4].try_into().ok()?) as u64,
                    i32::from_be_bytes(e[4..8].try_into().ok()?) as i64,
                )
            };
            if media_time < 0 {
                continue; // empty edit (a presentation delay), not priming
            }
            if trim.is_some() {
                return None;
            }
            let to_frames =
                |v: u64, scale: u32| (v as f64 * sample_rate as f64 / scale as f64).round() as u64;
            trim = Some(Trim {
                start: to_frames(media_time as u64, media_scale),
                valid: to_frames(duration, movie_scale),
            });
        }
        return trim;
    }
    None
}

/// Read the top-level `moov` box body, wherever it sits in the file.
fn read_mp4_moov(path: &str) -> Option<Vec<u8>> {
    const MAX_MOOV: u64 = 64 << 20;
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        let mut hdr = [0u8; 16];
        f.seek(SeekFrom::Start(pos)).ok()?;
        f.read_exact(&mut hdr[..8]).ok()?;
        let mut size = u32::from_be_bytes(hdr[0..4].try_into().ok()?) as u64;
        let mut head = 8;
        if size == 1 {
            f.read_exact(&mut hdr[8..16]).ok()?;
            size = u64::from_be_bytes(hdr[8..16].try_into().ok()?);
            head = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < head {
            return None;
        }
        if &hdr[4..8] == b"moov" {
            if size - head > MAX_MOOV {
                return None;
            }
            let mut body = vec![0u8; (size - head) as usize];
            f.read_exact(&mut body).ok()?;
            return Some(body);
        }
        pos = pos.checked_add(size)?;
    }
    None
}

/// Iterate the child boxes of an MP4 box body as `(type, body)`.
fn mp4_boxes(mut b: &[u8]) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(b.get(0..4)?.try_into().ok()?) as usize;
        let kind: &[u8; 4] = b.get(4..8)?.try_into().ok()?;
        let (head, size) = match size {
            0 => (8, b.len()),
            1 => (
                16,
                u64::from_be_bytes(b.get(8..16)?.try_into().ok()?) as usize,
            ),
            n => (8, n),
        };
        let body = b.get(head..size)?;
        b = &b[size..];
        Some((kind, body))
    })
}

fn mp4_child<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    mp4_boxes(b).find(|(k, _)| *k == kind).map(|(_, body)| body)
}

/// Timescale of an `mvhd`/`mdhd` body (both share the layout up to it).
fn mp4_timescale(b: &[u8]) -> Option<u32> {
    let at = if *b.first()? == 1 { 20 } else { 12 };
    let scale = u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?);
    (scale > 0).then_some(scale)
}

/// Parse a ReplayGain tag value, tolerating a trailing unit like "dB".
fn parse_rg(value: &str) -> Option<f32> {
    value
        .trim()
        .trim_end_matches(|c: char| c.is_alphabetic())
        .trim()
        .parse()
        .ok()
}

/// Per-channel (left, right) weights that fold `layout` down to stereo: front
/// left/right at full level, centre and surround channels at -3 dB into their
/// side, LFE dropped. Channels arrive in symphonia's canonical position-bit
/// order. Each side is normalised so its weights sum to at most 1, so a fold
/// can't clip (the ffmpeg default; a 5.1 track plays about 7.7 dB quieter).
fn stereo_fold(layout: &Channels) -> Vec<[f32; 2]> {
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let count = layout.count();
    let mask = match layout {
        Channels::Positioned(p) => Some(*p),
        // No positions: assume the WAVE default order for the count.
        _ => Position::from_count(count as u32),
    }
    .filter(|p| p.bits().count_ones() as usize == count);
    let Some(mask) = mask else {
        // Unknown layout: first two channels as left/right, as before.
        return (0..count)
            .map(|i| match i {
                0 => [1.0, 0.0],
                1 => [0.0, 1.0],
                _ => [0.0, 0.0],
            })
            .collect();
    };
    let mut fold: Vec<[f32; 2]> = mask
        .iter_names()
        .map(|(name, p)| match p {
            Position::FRONT_LEFT => [1.0, 0.0],
            Position::FRONT_RIGHT => [0.0, 1.0],
            _ if name.starts_with("LFE") => [0.0, 0.0],
            _ if name.contains("LEFT") => [H, 0.0],
            _ if name.contains("RIGHT") => [0.0, H],
            _ => [H, H],
        })
        .collect();
    for side in 0..2 {
        let sum: f32 = fold.iter().map(|w| w[side]).sum();
        if sum > 1.0 {
            fold.iter_mut().for_each(|w| w[side] /= sum);
        }
    }
    fold
}

fn open_format_reader(p: &str) -> Result<Box<dyn FormatReader>> {
    let path = PathBuf::from(p);
    let file = File::open(&path).map_err(|_| VoxError::FileOpen(p.to_string()))?;

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let probed = get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| VoxError::Decoder(e.to_string()))?;

    Ok(probed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No well-formed fixture should be flagged for a duration scan: non-MP3
    /// formats carry exact counts, and every MP3 here has a Xing/Info header.
    /// Guards against the detector over-flagging valid files (needless scans).
    #[test]
    fn valid_fixtures_are_not_scanned() {
        for f in [
            "sine.flac",
            "sine.aiff",
            "sine.alac.m4a",
            "sine.m4a",
            "sine.ogg",
            "sine.mp3",
            "part1.mp3",
            "part2.mp3",
            "Preludes, Op. 28 - No. 16 'Hades'.mp3",
        ] {
            let path = format!("tests/test_suite/{f}");
            let decoder = VoxDecoder::open(&path).unwrap_or_else(|e| panic!("open {f}: {e:?}"));
            assert!(
                !decoder.duration_estimated(),
                "{f} should not be flagged for a duration scan"
            );
        }
    }

    #[test]
    fn headerless_mp3_is_scanned() {
        // No Xing/LAME header (encoded with -write_xing 0): bitrate estimate only.
        let d = VoxDecoder::open("tests/test_suite/headerless.mp3").unwrap();
        assert!(d.duration_estimated());
    }

    #[test]
    fn stereo_fold_weights() {
        let stereo = stereo_fold(&Channels::Positioned(
            Position::FRONT_LEFT | Position::FRONT_RIGHT,
        ));
        assert_eq!(stereo, [[1.0, 0.0], [0.0, 1.0]]);

        // 5.1 in canonical order: FL FR FC LFE RL RR.
        let fold = stereo_fold(&Channels::Discrete(6));
        let near = |a: f32, b: f32| (a - b).abs() < 1e-6;
        // Left side: FL 1, FC and RL at -3 dB, normalised to sum to 1.
        assert!(near(fold[0][0], 1.0 / (1.0 + std::f32::consts::SQRT_2)));
        assert_eq!(fold[0][1], 0.0, "FL → left only");
        assert!(fold[2][0] > 0.0 && near(fold[2][0], fold[2][1]), "centre → both");
        assert_eq!(fold[3], [0.0, 0.0], "LFE dropped");
        assert!(fold[4][0] > 0.0 && fold[4][1] == 0.0, "rear left → left");
        assert!(near(fold.iter().map(|w| w[0]).sum(), 1.0), "a side can't clip");
    }

    #[test]
    fn parses_itunsmpb() {
        // Real iTunes value: 2112 priming, 588 padding, 0x3F31F6 real frames.
        let t = parse_itunsmpb(
            " 00000000 00000840 0000024C 00000000003F31F6 00000000 00000000 00000000 00000000",
        );
        assert_eq!(
            t,
            Some(Trim {
                start: 2112,
                valid: 0x3F31F6
            })
        );
        assert_eq!(parse_itunsmpb("garbage"), None);
        assert_eq!(
            parse_itunsmpb(" 00000000 00000000 00000000 0000000000000000"),
            None
        );
    }

    #[test]
    fn mp4_boxes_reject_malformed_sizes() {
        // Truncated and undersized boxes end iteration instead of panicking.
        assert_eq!(mp4_boxes(b"\0\0\0\x10moov").count(), 0);
        assert_eq!(mp4_boxes(b"\0\0\0\x04abcd").count(), 0);
        assert_eq!(mp4_boxes(b"\0\0\0\x08free\0\0\0\x08skip").count(), 2);
    }

    #[test]
    fn aac_priming_and_padding_are_trimmed() {
        // sine.m4a: 2.0 s of tone, encoded with 1024 priming frames (edit list
        // media_time) and padded to whole 1024-frame packets.
        let mut d = VoxDecoder::open("tests/test_suite/sine.m4a").unwrap();
        assert_eq!(
            d.trim,
            Some(Trim {
                start: 1024,
                valid: 88_200
            })
        );
        assert_eq!(d.playable_duration(), Some(2.0));

        let mut frames = 0u64;
        let mut first_signal = None;
        while let Some(buf) = d.next_packet().unwrap() {
            if first_signal.is_none() {
                first_signal = buf
                    .iter()
                    .position(|s| s.abs() > 1e-3)
                    .map(|i| frames + i as u64);
            }
            frames += buf.len() as u64; // mono
        }
        assert_eq!(frames, 88_200, "priming and padding must not be emitted");
        assert!(
            first_signal.unwrap() < 4,
            "audio starts at frame {first_signal:?}"
        );
    }

    #[test]
    fn aac_seek_accounts_for_trimmed_priming() {
        // A seek in playback time must land at the same audio a linear decode
        // reaches — the priming offset applies to container time only.
        let mut d = VoxDecoder::open("tests/test_suite/sine.m4a").unwrap();
        let landed = d.seek(1.0, &|| false).unwrap().unwrap();
        assert!((landed - 1.0).abs() < 0.05, "landed at {landed}");
        let mut rest = 0u64;
        while let Some(buf) = d.next_packet().unwrap() {
            rest += buf.len() as u64;
        }
        let total = (landed * 44_100.0).round() as u64 + rest;
        assert!(total.abs_diff(88_200) <= 1, "landing + remainder = {total}");
    }

    #[test]
    fn non_aac_formats_are_not_trimmed() {
        for f in [
            "sine.flac",
            "sine.alac.m4a",
            "sine.mp3",
            "sine.ogg",
            "sine.wav",
        ] {
            let d = VoxDecoder::open(&format!("tests/test_suite/{f}")).unwrap();
            assert_eq!(d.trim, None, "{f}");
        }
    }

    #[test]
    fn parse_rg_tolerates_units() {
        assert_eq!(parse_rg("-6.0 dB"), Some(-6.0));
        assert_eq!(parse_rg("+2.35dB"), Some(2.35));
        assert_eq!(parse_rg("0.987654"), Some(0.987654));
        assert_eq!(parse_rg("garbage"), None);
    }

    #[test]
    fn linear_gain_modes_and_fallbacks() {
        let rg = ReplayGainInfo {
            track_gain_db: Some(-6.0),
            track_peak: Some(0.5),
            album_gain_db: None,
            album_peak: None,
        };

        assert_eq!(rg.linear_gain(ReplayGainMode::Off), 1.0);
        let track = rg.linear_gain(ReplayGainMode::Track);
        assert!((track - 0.501).abs() < 0.001);
        // Album falls back to track tags when album tags are absent
        assert_eq!(rg.linear_gain(ReplayGainMode::Album), track);
        // No tags at all → unity
        assert_eq!(
            ReplayGainInfo::default().linear_gain(ReplayGainMode::Track),
            1.0
        );
    }

    #[test]
    fn linear_gain_peak_clamps_amplification() {
        let rg = ReplayGainInfo {
            track_gain_db: Some(12.0), // ~3.98x, would clip
            track_peak: Some(0.8),
            album_gain_db: None,
            album_peak: None,
        };
        assert_eq!(rg.linear_gain(ReplayGainMode::Track), 1.0 / 0.8);
        // A peak over full scale needs the clamp most.
        let hot = ReplayGainInfo { track_peak: Some(1.25), ..rg };
        assert_eq!(hot.linear_gain(ReplayGainMode::Track), 0.8);
        // 16-bit-scale nonsense is ignored rather than muting the track.
        let bogus = ReplayGainInfo { track_peak: Some(32_000.0), ..rg };
        assert!(bogus.linear_gain(ReplayGainMode::Track) > 3.9);
    }

    // -- File-backed decode tests ----------------------------------
    // Exercise the real Symphonia path so codec/registry regressions surface.

    const SAMPLE_MP3: &str = "tests/test_suite/Preludes, Op. 28 - No. 16 'Hades'.mp3";

    #[test]
    fn open_reports_audio_format() {
        let d = VoxDecoder::open(SAMPLE_MP3).unwrap();
        assert!(d.info.sample_rate > 0);
        assert!(d.info.channels > 0);
        assert_eq!(d.path(), SAMPLE_MP3);
    }

    #[test]
    fn open_nonexistent_errors() {
        assert!(VoxDecoder::open("tests/test_suite/does_not_exist.mp3").is_err());
    }

    #[test]
    fn open_non_audio_errors() {
        assert!(VoxDecoder::open("tests/test_suite/invalid_filetype.txt").is_err());
    }

    #[test]
    fn playable_duration_is_positive() {
        let d = VoxDecoder::open(SAMPLE_MP3).unwrap();
        let dur = d.playable_duration().expect("mp3 should report a duration");
        assert!(dur > 0.0, "got {dur}");
    }

    #[test]
    fn next_packet_yields_interleaved_frames() {
        let mut d = VoxDecoder::open(SAMPLE_MP3).unwrap();
        let channels = d.info.channels;
        let buf = d
            .next_packet()
            .unwrap()
            .expect("expected at least one decoded packet");
        assert!(!buf.is_empty());
        assert_eq!(buf.len() % channels, 0, "buffer must be whole frames");
    }

    #[test]
    fn seek_lands_near_target() {
        let mut d = VoxDecoder::open(SAMPLE_MP3).unwrap();
        let landed = at(&mut d, 5.0);
        assert!((landed - 5.0).abs() < 0.5, "landed at {landed}");
    }

    #[test]
    fn seek_backward_returns_to_start() {
        let mut d = VoxDecoder::open(SAMPLE_MP3).unwrap();
        at(&mut d, 5.0);
        let landed = at(&mut d, 0.0);
        assert!(landed < 0.5, "landed at {landed}");
    }

    fn at(d: &mut VoxDecoder, secs: f64) -> f64 {
        d.seek(secs, &|| false).unwrap().expect("not cancelled")
    }

    /// Up to `max` interleaved samples from the decoder's current position.
    fn take(d: &mut VoxDecoder, max: usize) -> Vec<f32> {
        let mut out = Vec::new();
        while out.len() < max {
            match d.next_packet().unwrap() {
                Some(b) => out.extend_from_slice(b),
                None => break,
            }
        }
        out.truncate(max);
        out
    }

    #[test]
    fn seeks_are_frame_exact() {
        // Audio after a seek must be the same audio a straight decode has there:
        // nothing skipped at 0, no landing early or late. Lossy codecs only
        // reconverge approximately, hence the tolerance.
        for f in [
            "sine.flac",
            "sine.aiff",
            "sine.alac.m4a",
            "sine.wav",
            "part1.mp3",
            "headerless_vbr.mp3",
            "gapless/half_b.m4a",
            "gapless/half_b.ogg",
            "gapless/half_b.opus",
            "cued.webm",
        ] {
            let mut d = VoxDecoder::open(&format!("tests/test_suite/{f}")).unwrap();
            let (ch, rate) = (d.info.channels, d.info.sample_rate as f64);
            let full = take(&mut d, usize::MAX);
            let len = (full.len() / ch) as f64 / rate;
            for frac in [0.0, 0.6, 0.03, 0.93, 0.3] {
                let secs = len * frac;
                let landed = at(&mut d, secs);
                assert!((landed - secs).abs() < 0.0011, "{f}: {secs} landed {landed}");
                let start = (landed * rate).round() as usize * ch;
                let got = take(&mut d, 4096.min(full.len() - start));
                assert!(!got.is_empty(), "{f}: no audio after seek to {secs}");
                // Opus timestamps after a seek include the encoder's pre-skip, so
                // it sits a constant few ms (<= 312 frames) early.
                let opus = f.ends_with(".opus") || f.ends_with(".webm");
                let slack = if opus && secs > 0.0 { 312 } else { 0 };
                let rms = (0..=slack)
                    .filter_map(|early: usize| full.get(start.checked_sub(early * ch)?..))
                    .map(|want| {
                        let err: f32 = got.iter().zip(want).map(|(a, b)| (a - b).powi(2)).sum();
                        (err / got.len() as f32).sqrt()
                    })
                    .fold(f32::MAX, f32::min);
                assert!(rms < 0.02, "{f}: seek to {secs}: rms error {rms}");
            }
        }
    }

    #[test]
    fn seek_past_the_end_reports_the_end() {
        let mut d = VoxDecoder::open("tests/test_suite/headerless_vbr.mp3").unwrap();
        let landed = at(&mut d, 500.0);
        assert!((landed - 10.0).abs() < 0.2, "landed at {landed}");
        assert!(d.next_packet().unwrap().is_none());
    }

    #[test]
    fn headerless_mp3_plays_past_a_short_estimate() {
        // 1 s at 160k then 9 s at 32k: estimated far shorter than it is, and the
        // reader used to cut playback off there.
        let mut d = VoxDecoder::open("tests/test_suite/headerless_vbr.mp3").unwrap();
        assert!(d.playable_duration().unwrap() < 5.0);
        let secs = take(&mut d, usize::MAX).len() as f64 / d.info.sample_rate as f64;
        assert!((secs - 10.0).abs() < 0.2, "decoded {secs}");
    }

    #[test]
    fn a_seek_can_be_cancelled() {
        let mut d = VoxDecoder::open(SAMPLE_MP3).unwrap();
        assert_eq!(d.seek(5.0, &|| true), Ok(None));
        assert!((at(&mut d, 5.0) - 5.0).abs() < 0.001, "still usable afterwards");
    }

    #[test]
    fn panics_become_errors() {
        assert!(matches!(caught::<()>(|| panic!("boom")), Err(VoxError::Decoder(_))));
        assert_eq!(caught(|| Ok(1)), Ok(1));
    }

    // A cue-less matroska/webm: its reader only indexes clusters it has read, so
    // `format.seek` returns Ok while staying put on a backward seek into an
    // un-indexed region. Guards the reopen-based fallback that lands correctly.
    const CUELESS_WEBM: &str = "tests/test_suite/sine.webm";

    #[test]
    fn seek_backward_after_forward_seek_lands_on_target() {
        let mut d = VoxDecoder::open(CUELESS_WEBM).unwrap();
        // Forward seek leaves the region before it un-indexed (the case where a
        // naive backward seek silently stays put at ~8s).
        at(&mut d, 8.0);
        let landed = at(&mut d, 2.0);
        assert!((landed - 2.0).abs() < 0.5, "landed at {landed}, expected ~2s");
    }

    #[test]
    fn seek_to_zero_on_cueless_webm_succeeds() {
        let mut d = VoxDecoder::open(CUELESS_WEBM).unwrap();
        at(&mut d, 8.0);
        // Seek-to-0 is rejected/ignored by the reader; the linear tier handles it.
        let landed = at(&mut d, 0.0);
        assert!(landed < 0.5, "landed at {landed}, expected ~0s");
    }
}
