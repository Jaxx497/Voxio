use crate::{
    decoder::{ReplayGainMode, VoxDecoder, caught},
    error::{Result, VoxError},
    event::{EndReason, StartReason, VoxEvent},
    output::AudioBinding,
    resampler::VoxResampler,
    scan,
    state::SharedState,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Select, Sender, TryRecvError};
use rtrb::Producer;
use std::{
    collections::VecDeque,
    mem,
    path::PathBuf,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How often the idle worker wakes to adopt pending rebinds.
const IDLE_POLL: Duration = Duration::from_millis(100);
/// Audio decoded before a play/seek goes audible. Must exceed the device's
/// callback period (up to ~85 ms on some ALSA/PulseAudio setups), or the first
/// callback underruns mid-fade-in; anything past the ring waits in `carry`.
const SEEK_PREFILL_MS: usize = 100;
/// Longest wait for the callback to fade out and drain before a play or seek.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
/// A slow seek runs at least this long before a newer command may interrupt it,
/// so a burst of seeks still makes progress.
const SEEK_MIN_RUN: Duration = Duration::from_millis(100);
const PENDING_CAPACITY: usize = 8192;
/// While a fully-decoded track plays out with nothing queued, its resampler
/// tail is held back until the ring is down to this much audio, so a late
/// `set_next` can still continue the same filter seamlessly.
///
/// The drain margins cover a late wake-up: timed waits on Windows can
/// oversleep by up to the ~15.6 ms default timer period.
const DRAIN_FLUSH_MS: usize = 50;
/// How often a draining track re-checks the ring.
const DRAIN_POLL: Duration = Duration::from_millis(2);
/// ReplayGain changes mid-track ramp over this long instead of stepping.
const GAIN_RAMP_MS: f32 = 10.0;

pub(crate) enum SeekPosition {
    Absolute(f64),
    Relative(f64),
}

pub(crate) enum VoxCommand {
    Play(String),
    QueueNext(String),
    ClearNext,
    Seek(SeekPosition),
    Pause,
    Resume,
    ReplayGain(ReplayGainMode),
    Stop,
    Shutdown,
}

enum Flow {
    Continue,
    Shutdown,
}

/// A gapless handoff the worker has made but the listener can't hear yet: the
/// ring still holds the ended track's tail. Announced once the callback plays
/// past the boundary (see [`SharedState::cross_handoff`]).
struct Handoff {
    /// Ring read index at which the next track becomes audible.
    at: u64,
    ended: Option<PathBuf>,
    started: VoxEvent,
    duration: f64,
    /// Path to scan for a true length, when the reported one is an estimate.
    scan: Option<String>,
}

/// ReplayGain, applied to decoded input before resampling so every sample
/// carries its own track's gain from the gapless boundary on. `play` snaps to
/// the new gain (it fades in anyway); a gapless start or a mode change ramps,
/// since a step mid-waveform clicks.
struct Gain {
    current: f32,
    target: f32,
}

impl Gain {
    fn set(&mut self, target: f32, snap: bool) {
        self.target = target;
        if snap {
            self.current = target;
        }
    }

    fn apply(&mut self, samples: &mut [f32], channels: usize, rate: u32) {
        if self.current == self.target {
            if self.current != 1.0 {
                samples.iter_mut().for_each(|s| *s *= self.current);
            }
            return;
        }
        let step = 1.0 / (rate as f32 * GAIN_RAMP_MS / 1000.0);
        for frame in samples.chunks_mut(channels.max(1)) {
            let d = self.target - self.current;
            self.current = if d.abs() <= step {
                self.target
            } else {
                self.current + step.copysign(d)
            };
            frame.iter_mut().for_each(|s| *s *= self.current);
        }
    }
}

struct QueuedSource {
    decoder: VoxDecoder,
    resampler: Option<VoxResampler>,
    input_channels: usize,
}

struct VoxWorker {
    rx: Receiver<VoxCommand>,
    bindings: Receiver<AudioBinding>,
    events: Sender<VoxEvent>,
    producer: Producer<f32>,
    state: Arc<SharedState>,
    output_rate: u32,
    output_channels: usize,

    current: Option<VoxDecoder>,
    next: Option<QueuedSource>,
    resampler: Option<VoxResampler>,
    pending: Vec<f32>,
    input_channels: usize,
    /// The current track's stereo fold weights (see `decoder::stereo_fold`).
    fold: Vec<[f32; 2]>,
    rg_mode: ReplayGainMode,
    gain: Gain,
    /// Set by any seek on the current track. A seek invalidates the decoder's
    /// `frames_emitted` tally, so end-of-track duration reconciliation is skipped.
    seeked: bool,
    /// Samples ever written to the current ring — pairs with the callback's
    /// read index to place gapless boundaries exactly.
    written: u64,
    /// Mapped output that didn't fit the ring. The worker never blocks on a full
    /// ring: it parks, so commands act at once, and nothing more is decoded until
    /// this has gone out (see [`VoxWorker::push_carry`]).
    carry: Vec<f32>,
    /// Target of a seek that a newer command interrupted; tried again once that
    /// command has been handled, unless it made the seek moot.
    retry_seek: Option<f64>,
    /// `Play` commands received but not yet settled in [`SharedState`].
    plays_taken: u32,
    /// Gapless handoffs made but not yet audible, oldest first. Only the front
    /// is armed in [`SharedState`]; more than one means a queued track is
    /// shorter than the ring.
    handoffs: VecDeque<Handoff>,
    /// The current track is fully decoded and nothing is queued: its tail is
    /// playing out (see [`VoxWorker::drain_step`]).
    draining: bool,
}

pub(crate) fn spawn(
    rx: Receiver<VoxCommand>,
    bindings: Receiver<AudioBinding>,
    events: Sender<VoxEvent>,
    state: Arc<SharedState>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        // The supervisor ships the first binding before we start.
        let Ok(binding) = bindings.recv() else {
            return;
        };
        VoxWorker::new(rx, bindings, events, state, binding).run();
    })
}

impl VoxWorker {
    fn new(
        rx: Receiver<VoxCommand>,
        bindings: Receiver<AudioBinding>,
        events: Sender<VoxEvent>,
        state: Arc<SharedState>,
        binding: AudioBinding,
    ) -> Self {
        VoxWorker {
            rx,
            bindings,
            events,
            producer: binding.producer,
            state,
            output_rate: binding.output_rate,
            output_channels: binding.output_channels,

            current: None,
            next: None,
            resampler: None,
            pending: Vec::with_capacity(PENDING_CAPACITY),
            input_channels: 2,
            fold: Vec::new(),
            rg_mode: ReplayGainMode::default(),
            gain: Gain {
                current: 1.0,
                target: 1.0,
            },
            seeked: false,
            written: 0,
            carry: Vec::new(),
            retry_seek: None,
            plays_taken: 0,
            handoffs: VecDeque::new(),
            draining: false,
        }
    }

    fn run(&mut self) {
        loop {
            // A panic (symphonia on a malformed file) fails the track, not the engine.
            match caught(|| self.step()) {
                Ok(Flow::Continue) => {}
                Ok(Flow::Shutdown) => return,
                Err(e) => self.fail_current(e),
            }
        }
    }

    fn step(&mut self) -> Result<Flow> {
        if self.current.is_none() {
            return self.wait_for_command();
        }
        self.apply_bindings()?;
        if let Flow::Shutdown = self.poll_commands()? {
            return Ok(Flow::Shutdown);
        }
        announce_if_crossed(&mut self.handoffs, &self.state, &self.events);
        // Don't decode while paused or while the stream is being rebuilt.
        if self.state.is_paused() || self.state.is_rebuilding() {
            self.park_until_activity(IDLE_POLL);
        } else if let Some(wait) = self.push_carry() {
            self.park_until_activity(wait);
        } else if self.draining {
            self.drain_step()?;
        } else {
            self.decode_handler()?;
        }
        Ok(Flow::Continue)
    }

    /// Block until a command or rebind binding is ready, or `timeout` elapses.
    /// Consumes nothing — the next loop iteration's `apply_bindings`/
    /// `poll_commands` drain whatever arrived.
    fn park_until_activity(&self, timeout: Duration) {
        let mut sel = Select::new();
        sel.recv(&self.rx);
        sel.recv(&self.bindings);
        let _ = sel.ready_timeout(timeout);
    }

    /// Move carried output into the ring. Returns how long to wait before trying
    /// again, or `None` once it has all gone out.
    ///
    /// Waits for a quarter-ring of room rather than any room: the ring stays at
    /// least 3/4 full, and the worker wakes a few dozen times a second instead of
    /// thousands.
    fn push_carry(&mut self) -> Option<Duration> {
        let batch = (self.producer.buffer().capacity() / 4).max(1);
        while !self.carry.is_empty() {
            let want = self.carry.len().min(batch);
            let available = self.producer.slots();
            if available < want {
                // Roughly the time the callback needs to free the deficit.
                let sps = self.output_rate as u64 * self.output_channels as u64;
                let micros = (want - available) as u64 * 1_000_000 / sps.max(1);
                return Some(Duration::from_micros(micros.clamp(200, 20_000)));
            }
            let n = self.carry.len().min(available);
            if let Ok(chunk) = self.producer.write_chunk_uninit(n) {
                chunk.fill_from_iter(self.carry.drain(..n));
                self.written += n as u64;
            }
        }
        None
    }

    /// Every play received so far has been acted on or superseded.
    fn settle_plays(&mut self) {
        self.state.settle_plays(mem::take(&mut self.plays_taken));
    }

    fn emit(&self, event: VoxEvent) {
        let _ = self.events.try_send(event);
    }

    /// Mark a freshly-started track: clear the seek flag and begin its epoch.
    fn begin_track(&mut self, decoder: &VoxDecoder) {
        self.seeked = false;
        begin_epoch(&self.state, &self.events, scan_path(decoder));
    }

    /// Announce pending gapless handoffs now, whether or not they're audible yet
    /// — anything that cuts or reports on the current track (seek, play, stop,
    /// rebind, track end) must first settle which track that is.
    fn resolve_handoff(&mut self) {
        self.state.clear_handoff();
        while let Some(h) = self.handoffs.pop_front() {
            announce(h, &self.state, &self.events);
        }
    }

    fn set_paused(&mut self, val: bool) {
        if self.state.is_paused() != val {
            self.state.set_paused(val);
            self.emit(VoxEvent::StateChanged { paused: val });
        }
    }

    fn fail_current(&mut self, error: VoxError) {
        self.resolve_handoff();
        self.emit(VoxEvent::Error {
            error,
            recoverable: false,
        });
        if let Some(current) = &self.current {
            self.emit(VoxEvent::TrackEnded {
                path: current.path().into(),
                reason: EndReason::Failed,
            });
        }
        self.stop_playback();
    }

    /// Recompute linear gain from `current`'s ReplayGain tags: snapped on `play`,
    /// ramped at a gapless start or a mode change.
    fn update_gain(&mut self, snap: bool) {
        let target = match &self.current {
            Some(d) => d.info.replaygain.linear_gain(self.rg_mode),
            None => 1.0,
        };
        self.gain.set(target, snap);
    }

    /// Adopt the latest stream rebind: swap in the new ring buffer and format,
    /// rebuild resamplers, and seek back to where playback was.
    fn apply_bindings(&mut self) -> Result<()> {
        let mut latest = None;
        while let Ok(b) = self.bindings.try_recv() {
            latest = Some(b);
        }
        let Some(binding) = latest else {
            return Ok(());
        };

        // An interrupted seek's target, else here — converted with the OLD format.
        let resume_at = self.retry_seek.take().unwrap_or_else(|| self.get_elapsed());
        self.resolve_handoff(); // the old ring (and its boundary) is gone
        self.producer = binding.producer;
        self.written = 0;
        self.carry.clear();
        self.output_rate = binding.output_rate;
        self.output_channels = binding.output_channels;
        self.pending.clear();

        if let Some(next) = self.next.as_mut() {
            next.resampler = VoxResampler::new(
                next.decoder.info.sample_rate,
                self.output_rate,
                self.output_channels,
            )?;
        }

        if let Some(current) = self.current.as_ref() {
            self.resampler = VoxResampler::new(
                current.info.sample_rate,
                self.output_rate,
                self.output_channels,
            )?;
            self.handle_seek(resume_at)?;
        }
        Ok(())
    }

    fn wait_for_command(&mut self) -> Result<Flow> {
        match self.rx.recv_timeout(IDLE_POLL) {
            Ok(cmd) => {
                self.apply_bindings()?;
                self.handle_command(cmd)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.apply_bindings()?;
                Ok(Flow::Continue)
            }
            Err(RecvTimeoutError::Disconnected) => Ok(Flow::Shutdown),
        }
    }

    /// Drain every queued command and coalesce them: the last play, seek, next,
    /// and pause state win, applied once. Only a seek actually executed costs a
    /// callback round-trip, so a backlog (key auto-repeat, a busy UI) collapses
    /// to one of each instead of replaying every step.
    fn poll_commands(&mut self) -> Result<Flow> {
        let mut pending_seek = self.retry_seek.take();
        let mut pending_next: Option<String> = None;
        let mut pending_play: Option<String> = None;
        let mut pending_pause: Option<bool> = None;

        loop {
            match self.rx.try_recv() {
                Ok(VoxCommand::Play(path)) => {
                    self.plays_taken += 1;
                    // A seek queued before the play targeted the old track, and
                    // playing unpauses.
                    pending_seek = None;
                    pending_next = None;
                    pending_pause = None;
                    pending_play = Some(path);
                }
                Ok(VoxCommand::Seek(pos)) => {
                    // Relative to a coalesced play, the new track starts at 0.
                    let base = pending_seek.unwrap_or_else(|| match pending_play {
                        Some(_) => 0.0,
                        None => self.get_elapsed(),
                    });
                    pending_seek = Some(match pos {
                        SeekPosition::Absolute(t) => t,
                        SeekPosition::Relative(d) => base + d,
                    });
                }
                Ok(VoxCommand::QueueNext(path)) => pending_next = Some(path),
                Ok(VoxCommand::ClearNext) => {
                    pending_next = None;
                    self.next = None;
                }
                Ok(VoxCommand::Pause) => pending_pause = Some(true),
                Ok(VoxCommand::Resume) => pending_pause = Some(false),
                // Gain is re-derived on every track start, so it needn't wait.
                Ok(VoxCommand::ReplayGain(mode)) => {
                    self.rg_mode = mode;
                    self.update_gain(false);
                }
                // Everything queued before a stop is moot.
                Ok(VoxCommand::Stop) => {
                    pending_play = None;
                    pending_seek = None;
                    pending_next = None;
                    pending_pause = None;
                    self.handle_command(VoxCommand::Stop)?;
                }
                Ok(VoxCommand::Shutdown) => return Ok(Flow::Shutdown),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(Flow::Shutdown),
            }
        }

        // Pause before moving (a scrub while paused stays silent), resume after
        // (the new position is ready before audio flows). A play unpauses itself.
        let pause_first = pending_pause == Some(true) && pending_play.is_none();
        if pause_first {
            self.set_paused(true);
        }

        if let Some(p) = pending_play {
            // A coalesced seek prefills at its target instead.
            self.handle_play(p, pending_seek.is_none())?;
        }

        // Queue before seeking: a seek past the end hands off to whatever is
        // queued, so `set_next` + `seek_to(past end)` must transition gaplessly.
        if let Some(p) = pending_next {
            self.set_next(p);
        }

        if let Some(t) = pending_seek {
            self.handle_seek(t)?;
        }

        if let Some(paused) = pending_pause
            && !pause_first
        {
            self.set_paused(paused);
        }

        Ok(Flow::Continue)
    }

    fn handle_command(&mut self, cmd: VoxCommand) -> Result<Flow> {
        match cmd {
            VoxCommand::Play(path) => {
                self.plays_taken += 1;
                self.handle_play(path, true)?
            }
            VoxCommand::QueueNext(path) => self.set_next(path),
            VoxCommand::ClearNext => self.next = None,
            VoxCommand::Seek(pos) => {
                let target = match pos {
                    SeekPosition::Absolute(t) => t,
                    SeekPosition::Relative(d) => self.get_elapsed() + d,
                };
                self.handle_seek(target)?;
            }
            VoxCommand::Pause => self.set_paused(true),
            VoxCommand::Resume => self.set_paused(false),
            VoxCommand::ReplayGain(mode) => {
                self.rg_mode = mode;
                self.update_gain(false);
            }
            VoxCommand::Stop => {
                self.resolve_handoff();
                if let Some(current) = &self.current {
                    self.emit(VoxEvent::TrackEnded {
                        path: current.path().into(),
                        reason: EndReason::Interrupted,
                    });
                }
                self.stop_playback();
            }
            VoxCommand::Shutdown => return Ok(Flow::Shutdown),
        }
        Ok(Flow::Continue)
    }

    /// `prefill`: decode-and-fill the ring now, so playback begins at once.
    fn handle_play(&mut self, path: String, prefill: bool) -> Result<()> {
        self.resolve_handoff();
        self.draining = false;
        self.state.start_seek();
        self.state.reset_samples();
        self.pending.clear();
        self.carry.clear();

        self.next = None;

        if let Some(old) = self.current.take() {
            self.emit(VoxEvent::TrackEnded {
                path: old.path().into(),
                reason: EndReason::Interrupted,
            });
        }

        match VoxDecoder::open(&path) {
            Ok(decoder) => {
                let info = decoder.info.clone();
                let duration = decoder.playable_duration().unwrap_or(0.0);

                self.state.set_duration_secs(duration);
                self.begin_track(&decoder);
                self.input_channels = info.channels;
                self.fold = info.fold.clone();
                self.resampler =
                    VoxResampler::new(info.sample_rate, self.output_rate, self.output_channels)?;
                self.current = Some(decoder);
                self.update_gain(true);

                self.state.set_active(true);
                self.settle_plays();
                self.set_paused(false);

                if prefill {
                    self.prefill_after_seek(0)?;
                }
                self.emit(VoxEvent::TrackStarted {
                    path: path.into(),
                    duration: Duration::from_secs_f64(duration),
                    sample_rate: info.sample_rate,
                    channels: info.channels,
                    reason: StartReason::Play,
                });
            }
            Err(e) => {
                self.settle_plays();
                self.state.set_active(false);
                self.emit(VoxEvent::Error {
                    error: e,
                    recoverable: true,
                });
                self.stop_playback();
            }
        }
        // With a seek to follow, stay silent until it has landed.
        if prefill {
            self.state.finish_seek();
        }
        Ok(())
    }

    fn set_next(&mut self, path: String) {
        if self.current.is_none() {
            // The track it was to follow ended first; it would never play.
            return self.emit(VoxEvent::Error {
                error: VoxError::NotActive,
                recoverable: true,
            });
        }
        let queued = VoxDecoder::open(&path).and_then(|decoder| {
            let resampler = VoxResampler::new(
                decoder.info.sample_rate,
                self.output_rate,
                self.output_channels,
            )?;
            Ok(QueuedSource {
                input_channels: decoder.info.channels,
                decoder,
                resampler,
            })
        });

        match queued {
            Ok(q) => {
                let info = q.decoder.info.clone();
                let duration = q.decoder.playable_duration().unwrap_or(0.0);
                self.emit(VoxEvent::NextReady {
                    path: q.decoder.path().into(),
                    duration: Duration::from_secs_f64(duration),
                    sample_rate: info.sample_rate,
                    channels: info.channels,
                });
                self.next = Some(q);
            }
            Err(e) => self.emit(VoxEvent::Error {
                error: e,
                recoverable: true,
            }),
        }
    }

    /// Where a seek counts as past the end. An estimated duration is no such
    /// limit until the scan has settled it: the audio may well run longer.
    fn known_duration(&self) -> Option<f64> {
        let decoder = self.current.as_ref()?;
        if !decoder.duration_estimated() {
            decoder.playable_duration()
        } else if self.state.duration_resolved() {
            Some(self.state.get_duration_secs())
        } else {
            None
        }
    }

    fn secs_to_samples(&self, secs: f64) -> u64 {
        (secs * self.output_rate as f64).round() as u64 * self.output_channels as u64
    }

    fn handle_seek(&mut self, target_secs: f64) -> Result<()> {
        self.resolve_handoff();
        self.draining = false;
        self.seeked = true;
        self.state.start_seek();

        if self.current.is_none() {
            self.state.finish_seek();
            return Ok(());
        }
        if let Some(duration) = self.known_duration()
            && target_secs >= duration
        {
            return self.end_by_seek(Some(duration));
        }

        let Self {
            current: Some(decoder),
            rx,
            state,
            ..
        } = self
        else {
            return Ok(());
        };
        let began = Instant::now();
        let cancel =
            || state.is_shutdown() || (began.elapsed() > SEEK_MIN_RUN && !rx.is_empty());
        match decoder.seek(target_secs.max(0.0), &cancel) {
            Ok(Some(secs)) => {
                self.clear_undelivered();
                self.prefill_after_seek(self.secs_to_samples(secs))?;
                self.state.finish_seek();
                Ok(())
            }
            // Stay silent and mid-seek; `poll_commands` picks it up again.
            Ok(None) => {
                self.retry_seek = Some(target_secs);
                Ok(())
            }
            Err(e) => {
                self.emit(VoxEvent::Error {
                    error: e,
                    recoverable: true,
                });
                self.end_by_seek(None)
            }
        }
    }

    /// Drop audio decoded but not yet in the ring, for a jump in position.
    fn clear_undelivered(&mut self) {
        self.pending.clear();
        self.carry.clear();
        if let Some(r) = &mut self.resampler {
            r.reset();
        }
    }

    /// A seek finished the track: drop what was buffered from before it, so none
    /// of the old position bleeds into the next track, and move on.
    fn end_by_seek(&mut self, duration: Option<f64>) -> Result<()> {
        self.clear_undelivered();
        self.wait_for_seek_drain();
        // The track is over: say so, so a rebind while it drains resumes at the
        // end instead of replaying from the pre-seek position.
        if let Some(d) = duration {
            self.state.set_samples(self.secs_to_samples(d));
        }
        self.state.finish_seek();
        self.handle_track_end()
    }

    /// Decode one packet into the ring; what doesn't fit goes to `carry`, which
    /// must be empty on entry.
    fn decode_handler(&mut self) -> Result<()> {
        if self.decode_packet()?.is_none() {
            return self.handle_track_end();
        }
        Ok(())
    }

    /// Decode, gain, map, and resample one packet. Returns the samples that went
    /// into the ring (the rest is in `carry`), or `None` at the end of the track.
    fn decode_packet(&mut self) -> Result<Option<usize>> {
        // Field-level borrows so the decoded slice (borrowing `current`) can
        // feed `pending`/`producer` directly, with no per-packet Vec copy.
        let (in_ch, out_ch) = (self.input_channels, self.output_channels);
        let Self {
            current,
            resampler,
            pending,
            producer,
            written,
            carry,
            gain,
            fold,
            ..
        } = self;
        let Some(decoder) = current.as_mut() else {
            return Ok(None);
        };
        let rate = decoder.info.sample_rate;
        let Some(samples) = decoder.next_packet()? else {
            return Ok(None);
        };
        gain.apply(samples, in_ch, rate);
        let mut pushed = 0;
        match resampler {
            // Map to the output layout first: the resampler then depends only on
            // the sample rate, so a channel-count change between gapless tracks
            // keeps the same running filter.
            Some(r) => {
                extend_mapped(pending, samples, in_ch, out_ch, fold);
                r.process(pending, |s| {
                    pushed += push_or_carry(producer, carry, s, out_ch, out_ch, &[]);
                })?;
            }
            None => pushed = push_or_carry(producer, carry, samples, in_ch, out_ch, fold),
        }
        *written += pushed as u64;
        Ok(Some(pushed))
    }

    /// At end of stream, reconcile the reported duration against what actually
    /// decoded — the reactive counterpart to the background scan, catching files
    /// that ended short of their stated length (truncated or over-tagged). Skipped
    /// after a seek, when `frames_emitted` is no longer the true length.
    fn reconcile_duration(&mut self) {
        if self.seeked {
            return;
        }
        let Some(decoder) = self.current.as_ref() else {
            return;
        };
        let secs = decoder.frames_emitted() as f64 / decoder.info.sample_rate.max(1) as f64;
        // Ended before it was even audible (shorter than the ring): the shared
        // duration still belongs to the track playing now, so correct the
        // pending handoff instead — its announcement publishes the fix.
        if let Some(h) = self.handoffs.back_mut() {
            h.duration = secs;
            return;
        }
        scan::publish_correction(&self.state, &self.events, decoder.path().into(), secs);
    }

    /// The decoder reached the end of the current track: hand off to the queued
    /// track, or — with nothing queued — let the tail play out (`drain_step`).
    fn handle_track_end(&mut self) -> Result<()> {
        if self.next.is_some() {
            self.advance()
        } else {
            self.draining = true;
            Ok(())
        }
    }

    /// One poll of a draining track. The track stays current while its tail
    /// plays, so a `set_next` that lands any time before the audio actually ends
    /// still hands off gaplessly; the ring keeps playing while we wait. Once
    /// it has played out, the track ends.
    ///
    /// Don't reset the position counter while draining: the callback keeps
    /// counting the tail as it plays, and zeroing early reads downstream as the
    /// track restarting. `stop_playback` resets once output is silent.
    fn drain_step(&mut self) -> Result<()> {
        if self.next.is_some() {
            return self.advance();
        }
        let queued = self.producer.buffer().capacity() - self.producer.slots();
        if self.resampler.as_ref().is_some_and(|r| !r.is_flushed()) {
            // Keep the filter running so a late `set_next` at the same rate
            // simply continues it — until the ring is low enough that the tail
            // must go out. (A track queued after that gets a fresh filter: still
            // exactly timed, but its edge meets the old one cold.)
            let low_water =
                self.output_rate as usize * self.output_channels * DRAIN_FLUSH_MS / 1000;
            if queued <= low_water {
                return self.flush_resampler();
            }
        } else if queued == 0 {
            self.finish_playback();
            return Ok(());
        }
        self.park_until_activity(DRAIN_POLL);
        Ok(())
    }

    /// Retire the current track (fully decoded) and start the queued one.
    fn advance(&mut self) -> Result<()> {
        self.draining = false;
        self.reconcile_duration();
        let ended = self.current.take().map(|d| PathBuf::from(d.path()));
        let queued = self.next.take().expect("advance needs a queued track");
        self.transition_to(ended, queued)
    }

    /// The last track has played out: end it and go idle.
    fn finish_playback(&mut self) {
        self.draining = false;
        // Settle any handoff first so durations/events refer to this track.
        self.resolve_handoff();
        self.reconcile_duration();
        if let Some(d) = self.current.take() {
            self.emit(VoxEvent::TrackEnded {
                path: d.path().into(),
                reason: EndReason::EndOfStream,
            });
        }
        self.stop_playback();
    }

    /// Hand off to the queued track. Decoding switches now; the position reset,
    /// duration swap, and Ended/Started events wait until the ring's tail of
    /// the ended track has played (see [`Handoff`]).
    fn transition_to(&mut self, ended: Option<PathBuf>, queued: QueuedSource) -> Result<()> {
        // Keep the running resampler (and its leftover input) when the next track
        // has the same sample rate, so the seam is one continuous filter. (It
        // runs in the output channel layout, so channel counts don't matter.) A
        // flushed resampler is spent — its filter is padded with silence — so
        // the next track gets its own.
        let same_format = match (&self.resampler, &queued.resampler) {
            (Some(curr), Some(next)) => !curr.is_flushed() && curr.input_rate() == next.input_rate(),
            (None, None) => true,
            _ => false,
        };

        // Output of the ended track that has yet to reach the ring.
        let owed = if same_format {
            self.resampler.as_ref().map_or(0, |r| {
                r.owed_output_frames(self.pending.len()) * self.output_channels
            })
        } else {
            self.flush_resampler()?;
            self.pending.clear();
            self.resampler = queued.resampler;
            0
        };
        let at = self.written + (self.carry.len() + owed) as u64;
        let info = queued.decoder.info.clone();
        let duration = queued.decoder.playable_duration().unwrap_or(0.0);
        if self.handoffs.is_empty() {
            self.state.set_handoff(at, duration);
        }
        // Drop the ended track's in-flight scan now (its tail is all that's
        // left); the next track's epoch and scan begin when it's announced.
        self.state.bump_track_epoch();
        self.handoffs.push_back(Handoff {
            at,
            ended,
            started: VoxEvent::TrackStarted {
                path: PathBuf::from(queued.decoder.path()),
                duration: Duration::from_secs_f64(duration),
                sample_rate: info.sample_rate,
                channels: info.channels,
                reason: StartReason::Gapless,
            },
            duration,
            scan: scan_path(&queued.decoder),
        });

        self.seeked = false;
        self.input_channels = queued.input_channels;
        self.fold = queued.decoder.info.fold.clone();
        self.current = Some(queued.decoder);
        // Ramp, don't snap: across a gapless seam the waveform may be
        // continuous, and a gain step there is a click.
        self.update_gain(false);
        Ok(())
    }

    /// Emit the resampler's remaining output (it runs in the output layout).
    fn flush_resampler(&mut self) -> Result<()> {
        let out_ch = self.output_channels;
        if let Some(r) = self.resampler.as_mut() {
            r.flush(&mut self.pending, |s| {
                self.written +=
                    push_or_carry(&mut self.producer, &mut self.carry, s, out_ch, out_ch, &[])
                        as u64;
            })?;
        }
        Ok(())
    }

    /// Set the position to `samples` and fill the ring from there.
    fn prefill_after_seek(&mut self, samples: u64) -> Result<()> {
        self.wait_for_seek_drain();
        // Only now: a callback that began before the seek may still have been
        // counting the old audio.
        self.state.set_samples(samples);

        // Stop at the target or once the ring is full (anything that didn't fit
        // is in `carry`) — the callback isn't draining yet, so waiting would hang.
        let target = (self.output_rate as usize * self.output_channels * SEEK_PREFILL_MS) / 1000;
        let mut prefilled = 0;
        while prefilled < target && self.carry.is_empty() {
            match self.decode_packet()? {
                Some(n) => prefilled += n,
                None => break,
            }
        }
        Ok(())
    }

    /// Wait for the audio callback to drain stale pre-seek audio. Needed even when
    /// the ring is empty: until it acks, the callback discards whatever it finds
    /// there, which would be the new audio.
    fn wait_for_seek_drain(&self) {
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while !self.state.seek_acked()
            && !self.state.is_shutdown()
            && !self.state.is_rebuilding() // that ring is about to be replaced
            && !self.producer.is_abandoned()
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn stop_playback(&mut self) {
        self.resolve_handoff();
        self.draining = false;
        self.retry_seek = None;
        self.settle_plays();
        self.state.bump_track_epoch(); // invalidate any in-flight duration scan
        self.state.reset_samples();
        self.state.set_active(false);
        self.state.finish_seek();
        self.resampler = None;
        self.pending.clear();
        self.carry.clear();
        self.current = None;
        self.next = None;
        self.emit(VoxEvent::Stopped);
    }

    /// Position in the worker's current track. During a pending handoff that's
    /// the queued track, which hasn't started playing yet.
    fn get_elapsed(&self) -> f64 {
        if self.state.handoff_pending() {
            return 0.0;
        }
        self.state.get_samples() as f64 / (self.output_rate as f64 * self.output_channels as f64)
    }
}

/// Output channel `out_c` (of `out_ch`) for `frame` of `in_ch`-channel input.
/// Same layout passes through; mono goes to front left/right; more channels
/// than a mono/stereo output fold down with `fold` (one (left, right) weight
/// per input channel, from the decoder). Otherwise extra channels pass in
/// order and missing ones are silent.
#[inline]
fn get_mapped_sample(
    samples: &[f32],
    frame: usize,
    out_c: usize,
    out_ch: usize,
    in_ch: usize,
    fold: &[[f32; 2]],
) -> f32 {
    let f = &samples[frame * in_ch..(frame + 1) * in_ch];
    if in_ch == out_ch {
        f[out_c]
    } else if in_ch == 1 {
        if out_c < 2 { f[0] } else { 0.0 }
    } else if out_ch <= 2 {
        let side = |s: usize| f.iter().zip(fold).map(|(x, w)| x * w[s]).sum::<f32>();
        if out_ch == 1 {
            (side(0) + side(1)) * 0.5
        } else {
            side(out_c)
        }
    } else if out_c < in_ch {
        f[out_c]
    } else {
        0.0
    }
}

/// Channel-mapped output samples starting at output index `start`,
/// advanced by a frame/channel cursor: one div/mod at construction rather than
/// per sample. Unbounded — the caller must `take` no more than
/// `frames * out_ch - start` or the sample lookup goes out of bounds.
fn mapped_samples<'a>(
    samples: &'a [f32],
    start: usize,
    in_ch: usize,
    out_ch: usize,
    fold: &'a [[f32; 2]],
) -> impl Iterator<Item = f32> + 'a {
    let mut frame = start / out_ch;
    let mut out_c = start % out_ch;
    std::iter::from_fn(move || {
        let s = get_mapped_sample(samples, frame, out_c, out_ch, in_ch, fold);
        out_c += 1;
        if out_c == out_ch {
            out_c = 0;
            frame += 1;
        }
        Some(s)
    })
}

/// Bump the track epoch (drops a prior track's in-flight scan) and, when `scan`
/// names a track whose duration is only an estimate, scan for its true length.
fn begin_epoch(state: &Arc<SharedState>, events: &Sender<VoxEvent>, scan: Option<String>) {
    let epoch = state.bump_track_epoch();
    if let Some(path) = scan {
        scan::spawn(path, epoch, Arc::clone(state), events.clone());
    }
}

fn scan_path(decoder: &VoxDecoder) -> Option<String> {
    decoder
        .duration_estimated()
        .then(|| decoder.path().to_string())
}

/// The queued track is now the audible one: publish its duration (the callback
/// already did if it crossed the boundary; a forced resolve didn't), start its
/// epoch, and emit the Ended/Started pair.
fn announce(h: Handoff, state: &Arc<SharedState>, events: &Sender<VoxEvent>) {
    state.set_duration_secs(h.duration);
    begin_epoch(state, events, h.scan);
    if let Some(path) = h.ended {
        let _ = events.try_send(VoxEvent::TrackEnded {
            path,
            reason: EndReason::EndOfStream,
        });
    }
    let _ = events.try_send(h.started);
}

/// Announce each queued handoff the callback has played past, arming the next.
fn announce_if_crossed(
    handoffs: &mut VecDeque<Handoff>,
    state: &Arc<SharedState>,
    events: &Sender<VoxEvent>,
) {
    while !handoffs.is_empty() && !state.handoff_pending() {
        if let Some(h) = handoffs.pop_front() {
            announce(h, state, events);
        }
        // Armed late, a boundary already behind the read index crosses on the
        // callback's next pass with the exact offset, so position stays true.
        if let Some(next) = handoffs.front() {
            state.set_handoff(next.at, next.duration);
        }
    }
}

/// Append `samples` to `pending`, mapped from `in_ch` to `out_ch` channels.
fn extend_mapped(
    pending: &mut Vec<f32>,
    samples: &[f32],
    in_ch: usize,
    out_ch: usize,
    fold: &[[f32; 2]],
) {
    let total = samples.len() / in_ch * out_ch;
    pending.extend(mapped_samples(samples, 0, in_ch, out_ch, fold).take(total));
}

/// Push what fits without blocking; the mapped remainder goes to `carry`.
/// Returns the count written to the ring.
fn push_or_carry(
    producer: &mut Producer<f32>,
    carry: &mut Vec<f32>,
    samples: &[f32],
    in_ch: usize,
    out_ch: usize,
    fold: &[[f32; 2]],
) -> usize {
    let total_out = samples.len() / in_ch * out_ch;
    let mut n = total_out.min(producer.slots());
    match producer.write_chunk_uninit(n) {
        Ok(chunk) => {
            chunk.fill_from_iter(mapped_samples(samples, 0, in_ch, out_ch, fold).take(n));
        }
        Err(_) => n = 0,
    }
    carry.extend(mapped_samples(samples, n, in_ch, out_ch, fold).take(total_out - n));
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtrb::{Consumer, RingBuffer};

    /// Read everything currently in the ring into a Vec.
    fn drain(consumer: &mut Consumer<f32>) -> Vec<f32> {
        let n = consumer.slots();
        let mut out = Vec::with_capacity(n);
        if let Ok(chunk) = consumer.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            out.extend_from_slice(a);
            out.extend_from_slice(b);
            chunk.commit_all();
        }
        out
    }

    // -- Channel mapping (get_mapped_sample) -----------------------

    const STEREO: [[f32; 2]; 2] = [[1.0, 0.0], [0.0, 1.0]];

    #[test]
    fn maps_stereo_down_to_mono_as_the_average() {
        // Previously mono output took the left channel and dropped the right.
        let stereo = [1.0, 3.0, 2.0, 6.0]; // (L0,R0, L1,R1)
        assert_eq!(get_mapped_sample(&stereo, 0, 0, 1, 2, &STEREO), 2.0);
        assert_eq!(get_mapped_sample(&stereo, 1, 0, 1, 2, &STEREO), 4.0);
    }

    #[test]
    fn maps_mono_to_front_left_and_right_only() {
        let mono = [5.0, 6.0];
        assert_eq!(get_mapped_sample(&mono, 0, 0, 2, 1, &[]), 5.0);
        assert_eq!(get_mapped_sample(&mono, 1, 1, 2, 1, &[]), 6.0);
        // On a 5.1 device, not into the centre, LFE, or surrounds.
        assert_eq!(get_mapped_sample(&mono, 0, 1, 6, 1, &[]), 5.0);
        assert_eq!(get_mapped_sample(&mono, 0, 3, 6, 1, &[]), 0.0);
    }

    #[test]
    fn folds_surround_to_stereo_with_the_weights() {
        // Previously 5.1 → stereo kept FL/FR and dropped the centre (vocals).
        let fold = [[0.5, 0.0], [0.0, 0.5], [0.25, 0.25], [0.0, 0.0], [0.25, 0.0], [0.0, 0.25]];
        let frame = [0.0, 0.0, 1.0, 1.0, 0.0, 0.0]; // centre + LFE only
        assert_eq!(get_mapped_sample(&frame, 0, 0, 2, 6, &fold), 0.25);
        assert_eq!(get_mapped_sample(&frame, 0, 1, 2, 6, &fold), 0.25);
    }

    #[test]
    fn same_layout_passes_through_and_missing_channels_are_silent() {
        assert_eq!(get_mapped_sample(&[1.0, 2.0], 0, 1, 2, 2, &[]), 2.0);
        // Stereo on a 5.1 device: front pair only.
        assert_eq!(get_mapped_sample(&[1.0, 2.0], 0, 1, 6, 2, &[]), 2.0);
        assert_eq!(get_mapped_sample(&[1.0, 2.0], 0, 2, 6, 2, &[]), 0.0);
    }

    // -- push_or_carry (non-blocking, overflow carried) -------------

    #[test]
    fn push_or_carry_downmixes() {
        let (mut p, mut c) = RingBuffer::<f32>::new(16);
        let mut carry = Vec::new();
        // stereo [L,R, L,R] → mono [avg0, avg1].
        let n = push_or_carry(&mut p, &mut carry, &[1.0, 9.0, 2.0, 8.0], 2, 1, &STEREO);
        assert_eq!(n, 2);
        assert_eq!(drain(&mut c), [5.0, 5.0]);
        assert!(carry.is_empty());
    }

    #[test]
    fn push_or_carry_upmixes_mono_to_stereo() {
        let (mut p, mut c) = RingBuffer::<f32>::new(16);
        let mut carry = Vec::new();
        let n = push_or_carry(&mut p, &mut carry, &[3.0, 4.0], 1, 2, &[]);
        assert_eq!(n, 4);
        assert_eq!(drain(&mut c), [3.0, 3.0, 4.0, 4.0]);
    }

    #[test]
    fn push_or_carry_keeps_what_does_not_fit() {
        // Previously the overflow was dropped — an audible skip after every seek
        // whose prefill overshot the ring.
        let (mut p, mut c) = RingBuffer::<f32>::new(3);
        let mut carry = Vec::new();
        // 2 mono frames → stereo = 4 samples, only 3 slots: the 4th is carried,
        // already mapped (R of frame 1).
        let n = push_or_carry(&mut p, &mut carry, &[1.0, 2.0], 1, 2, &[]);
        assert_eq!(n, 3);
        assert_eq!(drain(&mut c), [1.0, 1.0, 2.0]);
        assert_eq!(carry, [2.0]);
    }

    #[test]
    fn push_or_carry_into_full_ring_carries_all() {
        let (mut p, _c) = RingBuffer::<f32>::new(1);
        let mut carry = Vec::new();
        assert_eq!(push_or_carry(&mut p, &mut carry, &[9.0], 1, 1, &[]), 1);
        assert_eq!(push_or_carry(&mut p, &mut carry, &[1.0, 2.0], 1, 1, &[]), 0);
        assert_eq!(carry, [1.0, 2.0]);
    }

    // -- push_carry (parks instead of blocking) --------------------

    fn worker(capacity: usize) -> (VoxWorker, Consumer<f32>, Sender<VoxCommand>, Receiver<VoxEvent>) {
        let (producer, consumer) = RingBuffer::new(capacity);
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
        let binding = AudioBinding { producer, output_rate: 48_000, output_channels: 2 };
        let bindings = crossbeam_channel::never();
        let w = VoxWorker::new(cmd_rx, bindings, ev_tx, Arc::default(), binding);
        (w, consumer, cmd_tx, ev_rx)
    }

    #[test]
    fn push_carry_moves_what_fits_and_keeps_order() {
        let (mut w, mut c, _tx, _ev) = worker(8);
        w.carry = (0..20).map(|i| i as f32).collect();
        let mut out = Vec::new();
        while w.push_carry().is_some() {
            out.extend(drain(&mut c));
        }
        out.extend(drain(&mut c));
        assert_eq!(out, (0..20).map(|i| i as f32).collect::<Vec<_>>());
        assert_eq!(w.written, 20);
    }

    #[test]
    fn push_carry_waits_for_a_quarter_ring() {
        let (mut w, mut c, _tx, _ev) = worker(8);
        w.carry = vec![0.0; 20];
        assert!(w.push_carry().is_some()); // ring now full
        c.pop().unwrap();
        w.push_carry();
        assert_eq!(w.written, 8, "one free slot isn't worth a write");
        c.pop().unwrap();
        w.push_carry();
        assert_eq!(w.written, 10);
    }

    #[test]
    fn a_full_ring_does_not_hold_up_commands() {
        // Nothing reads this ring. A blocking push would never return.
        let (mut w, _c, tx, ev) = worker(64);
        w.current = Some(VoxDecoder::open("tests/test_suite/sine.flac").unwrap());
        for _ in 0..5 {
            w.step().unwrap();
        }
        assert!(!w.carry.is_empty());
        tx.send(VoxCommand::Stop).unwrap();
        w.step().unwrap();
        assert!(w.current.is_none() && w.carry.is_empty());
        assert!(matches!(ev.try_recv(), Ok(VoxEvent::TrackEnded { .. })));
    }

    #[test]
    fn interrupted_seek_is_retried_unless_moot() {
        let (mut w, _c, tx, _ev) = worker(48_000);
        w.current = Some(VoxDecoder::open("tests/test_suite/part1.mp3").unwrap());
        w.state.set_shutdown(); // cancels seeks, and skips the drain wait
        w.handle_seek(3.0).unwrap();
        assert_eq!(w.retry_seek, Some(3.0));
        // A relative seek builds on the interrupted one.
        tx.send(VoxCommand::Seek(SeekPosition::Relative(1.0))).unwrap();
        w.poll_commands().unwrap();
        assert_eq!(w.retry_seek, Some(4.0));
        tx.send(VoxCommand::Stop).unwrap();
        w.poll_commands().unwrap();
        assert_eq!(w.retry_seek, None);
    }

    #[test]
    fn prefill_waits_for_the_drain_even_with_an_empty_ring() {
        // Until the callback acks a seek it discards what it finds in the ring,
        // so filling it early loses the start of the track.
        let (mut w, c, _tx, _ev) = worker(48_000);
        w.current = Some(VoxDecoder::open("tests/test_suite/sine.flac").unwrap());
        w.state.start_seek();
        let state = Arc::clone(&w.state);
        let callback = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let early = c.slots();
            state.ack_seek(state.seek_epoch());
            thread::sleep(Duration::from_millis(100));
            (early, c.slots())
        });
        w.prefill_after_seek(0).unwrap();
        let (early, after) = callback.join().unwrap();
        assert_eq!(early, 0, "wrote before the ack");
        assert!(after > 0);
    }

    #[test]
    fn set_next_with_nothing_playing_is_an_error() {
        let (mut w, _c, _tx, ev) = worker(8);
        w.set_next("tests/test_suite/sine.flac".into());
        assert!(w.next.is_none());
        assert!(matches!(
            ev.try_recv(),
            Ok(VoxEvent::Error { error: VoxError::NotActive, .. })
        ));
    }

    // -- ReplayGain application ------------------------------------

    #[test]
    fn gain_snaps_on_track_start() {
        let mut g = Gain { current: 1.0, target: 1.0 };
        g.set(0.5, true);
        let mut s = [1.0f32; 4];
        g.apply(&mut s, 2, 48_000);
        assert_eq!(s, [0.5; 4]);
    }

    #[test]
    fn gain_change_mid_track_ramps_without_a_step() {
        let mut g = Gain { current: 1.0, target: 1.0 };
        g.set(0.25, false);
        let mut s = vec![1.0f32; 2 * 960]; // 20 ms stereo at 48k
        g.apply(&mut s, 2, 48_000);
        // Both channels of a frame get the same gain, and no frame-to-frame
        // jump exceeds one ramp step.
        let step = 1.0 / (48_000.0 * GAIN_RAMP_MS / 1000.0);
        for f in s.chunks(2) {
            assert_eq!(f[0], f[1]);
        }
        for w in s.chunks(2).collect::<Vec<_>>().windows(2) {
            assert!((w[0][0] - w[1][0]).abs() <= step + 1e-6);
        }
        assert_eq!(*s.last().unwrap(), 0.25, "ramp completes within 20 ms");
    }
}
