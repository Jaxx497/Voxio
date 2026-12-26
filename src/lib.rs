//! A lightweight, responsive audio playback library.
//!
//! [`Vox`] is the engine handle: open it, play files, and drive playback
//! (pause, resume, seek, gapless next). Lifecycle [`VoxEvent`]s arrive on the
//! [`VoxEvents`] receiver returned alongside the handle, and the engine
//! transparently recovers from output-device changes.
//!
//! # Examples
//!
//! ```no_run
//! use std::time::Duration;
//! use voxio::{Vox, VoxEvent};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let (vox, events) = Vox::new()?;
//! vox.play("track.mp3")?;
//! vox.set_next("track2.flac")?; // prime the next track for a gapless handoff
//!
//! while let Some(event) = events.recv_active(Duration::from_millis(50)) {
//!     if let VoxEvent::TrackStarted { path, .. } = event {
//!         println!("Now playing: {}", path.display());
//!     }
//! }
//! # Ok(())
//! # }
//! ```

mod command;
mod config;
mod decoder;
mod error;
mod event;
mod output;
mod resampler;
mod scan;
mod state;
mod tap;
mod watchdog;
mod waveform;

pub use crate::waveform::{BinMetric, Waveform, WaveformOptions};
use crate::{
    command::{SeekPosition, VoxCommand},
    error::Result,
    output::OutputControl,
    state::SharedState,
};
pub use crate::{
    config::VoxConfig,
    decoder::ReplayGainMode,
    error::VoxError,
    event::{EndReason, RebindReason, StartReason, VoxEvent, VoxEvents},
    tap::TapHandle,
};
use crossbeam_channel::{self, Sender};
use std::{path::Path, sync::Arc, thread::JoinHandle, time::Duration};

const CHANNEL_COUNT: usize = 32;
const EVENT_CAPACITY: usize = 256;

/// The engine handle.
///
/// `Vox` is `Send` but not `Sync`: own it from a single thread (or move it
/// between threads), driving playback through it there. To work from other
/// threads, use the handles it hands out — the [`VoxEvents`] receiver and the
/// [`TapHandle`] from [`take_tap`](Self::take_tap) are both `Send` and can move
/// to their own threads.
pub struct Vox {
    state: Arc<SharedState>,
    commands: Sender<VoxCommand>,
    output_ctrl: Sender<OutputControl>,
    tap: Option<TapHandle>,
    threads: [Option<JoinHandle<()>>; 3],
}

// Fail build if Vox somehow becomes !Send
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Vox>();
};

impl Vox {
    /// Build the engine: spawns the audio supervisor, decoder worker, and
    /// watchdog threads. Returns a [`Vox`] handle and an [`VoxEvents`] receiver.
    fn init(config: VoxConfig) -> Result<(Vox, VoxEvents)> {
        let state = Arc::new(SharedState::default());
        state.set_volume(1.0); // default is unity; SharedState::default() alone is silence

        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded(CHANNEL_COUNT);
        let (event_tx, event_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (binding_tx, binding_rx) = crossbeam_channel::unbounded();
        let (tap_tx, tap_rx) = crossbeam_channel::unbounded();
        let (init_tx, init_rx) = crossbeam_channel::bounded(1);

        let supervisor = output::spawn(
            Arc::clone(&state),
            ctrl_rx,
            ctrl_tx.clone(),
            event_tx.clone(),
            binding_tx,
            tap_tx,
            init_tx,
            config.buffer_ms,
            config.tap_capacity,
        );

        // The supervisor builds the first (!Send) stream on its thread; surface
        // its result here so device-init failures reach the caller.
        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = supervisor.join();
                return Err(e);
            }
            Err(_) => {
                let _ = supervisor.join();
                return Err(VoxError::Device("output supervisor failed".into()));
            }
        }

        let tap = match tap_rx.recv() {
            Ok(tap) => tap,
            Err(_) => {
                let _ = supervisor.join();
                return Err(VoxError::Device("output supervisor failed".into()));
            }
        };

        let worker = command::spawn(cmd_rx, binding_rx, event_tx, Arc::clone(&state));
        let watchdog = watchdog::spawn(
            Arc::clone(&state),
            ctrl_tx.clone(),
            config.watchdog_tick,
            config.zombie_ticks,
        );
        let events = VoxEvents::new(event_rx, Arc::clone(&state));
        let tap = TapHandle::new(tap, tap_rx, Arc::clone(&state));

        Ok((
            Vox {
                state,
                commands: cmd_tx,
                output_ctrl: ctrl_tx,
                tap: Some(tap),
                threads: [Some(worker), Some(supervisor), Some(watchdog)],
            },
            events,
        ))
    }

    /// Builds the engine with default configuration.
    ///
    /// # Errors
    ///
    /// Returns [`VoxError::Device`] if the output device cannot be initialized.
    pub fn new() -> Result<(Vox, VoxEvents)> {
        Self::init(VoxConfig::default())
    }

    /// Builds the engine with custom configuration.
    ///
    /// # Errors
    ///
    /// Returns [`VoxError::Device`] if the output device cannot be initialized.
    pub fn new_with_config(config: VoxConfig) -> Result<(Vox, VoxEvents)> {
        Self::init(config)
    }

    /// Plays an audio track from a filesystem path.
    ///
    /// [`is_active`](Self::is_active) is `true` as soon as this returns `Ok`,
    /// so a `while vox.is_active()` wait loop can follow a `play` directly.
    ///
    /// Interrupting a playing track emits
    /// [`TrackEnded`](VoxEvent::TrackEnded) with
    /// [`EndReason::Interrupted`] for the old track *before*
    /// [`TrackStarted`](VoxEvent::TrackStarted) for the new one; calling `play`
    /// on an idle engine emits only `TrackStarted`. Consumers that wait for
    /// `TrackStarted` should skip the intervening `TrackEnded`.
    ///
    /// # Errors
    ///
    /// Returns [`VoxError::FileOpen`] if the path is not a readable file, or
    /// [`VoxError::ChannelClosed`] if the engine has shut down.
    pub fn play<S: AsRef<str>>(&self, s: S) -> Result<()> {
        let input = s.as_ref();

        if !Path::new(input).is_file() {
            return Err(VoxError::FileOpen(input.to_string()));
        }

        self.state.queue_play();
        self.send(VoxCommand::Play(input.to_string()))
            .inspect_err(|_| self.state.settle_plays(1))
    }

    /// Pauses playback.
    pub fn pause(&self) {
        self.dispatch(VoxCommand::Pause);
    }

    /// Resumes playback.
    pub fn resume(&self) {
        self.dispatch(VoxCommand::Resume);
    }

    /// Stops all playback and clears any queued next track.
    pub fn stop(&self) {
        self.dispatch(VoxCommand::Stop);
    }

    /// Seeks to an absolute position, in seconds.
    ///
    /// Seeking past the end of the track ends it (EOF).
    pub fn seek_to(&self, secs: f64) {
        self.dispatch(VoxCommand::Seek(SeekPosition::Absolute(secs)));
    }

    /// Seeks relative to the current position, in seconds.
    ///
    /// Seeking past the end of the track ends it (EOF).
    pub fn seek_relative(&self, delta: f64) {
        self.dispatch(VoxCommand::Seek(SeekPosition::Relative(delta)));
    }

    /// Primes a track for gapless playback after the current one.
    ///
    /// Requires an active track: the primed track transitions from the current
    /// one, so [`is_active`](Self::is_active) must be `true` (playing or paused).
    ///
    /// This is **not** a queue: each call overwrites the previously primed
    /// track. Once a transition takes place the primed track is cleared, and
    /// starting a new track with [`play`](Self::play) also discards it.
    ///
    /// If the current track finishes before the engine gets to this call, the
    /// track can't be primed: a [`VoxEvent::Error`] with
    /// [`VoxError::NotActive`] is emitted instead of
    /// [`NextReady`](VoxEvent::NextReady).
    ///
    /// # Errors
    ///
    /// Returns [`VoxError::NotActive`] if no track is playing or paused,
    /// [`VoxError::FileOpen`] if the path is not a readable file, or
    /// [`VoxError::ChannelClosed`] if the engine has shut down.
    pub fn set_next<S: AsRef<str>>(&self, s: S) -> Result<()> {
        if !self.is_active() {
            return Err(VoxError::NotActive);
        }

        let path = s.as_ref();
        if !Path::new(path).is_file() {
            return Err(VoxError::FileOpen(path.to_string()));
        }

        self.send(VoxCommand::QueueNext(path.to_string()))
    }

    /// Clears any track primed via [`set_next`](Self::set_next).
    pub fn clear_next(&self) {
        self.dispatch(VoxCommand::ClearNext);
    }

    /// Sets the ReplayGain mode. Takes effect immediately for the current track and
    /// all subsequent tracks. Untagged tracks play at unity gain.
    pub fn set_replaygain(&self, mode: ReplayGainMode) {
        self.dispatch(VoxCommand::ReplayGain(mode));
    }

    /// Sets the output volume on a perceptual scale, clamped to `0.0..=1.5`.
    ///
    /// `0.0` is silence, `1.0` is unity (unchanged), and values up to `1.5`
    /// amplify (up to +7 dB; peaks near the output's range are soft-clipped). NaN is
    /// ignored. The
    /// scale is perceptual — a square-law taper is applied internally so equal
    /// steps sound like equal loudness changes.
    ///
    /// Takes effect immediately, even while paused, and is smoothed over a few
    /// milliseconds to avoid clicks. The volume also scales the visualization
    /// [tap](Self::take_tap), so meters and scopes reflect the audible output.
    pub fn set_volume(&self, volume: f32) {
        self.state.set_volume(volume);
    }

    /// Returns the current volume on the perceptual `0.0..=1.5` scale — the last
    /// value passed to [`set_volume`](Self::set_volume) (clamped). Defaults to `1.0`.
    pub fn volume(&self) -> f32 {
        self.state.volume()
    }

    /// Takes the visualization tap as a standalone [`TapHandle`].
    ///
    /// Returned once; `None` on subsequent calls. The handle is `Send`, so move
    /// it to your render/visualization thread and poll [`TapHandle::latest`].
    pub fn take_tap(&mut self) -> Option<TapHandle> {
        self.tap.take()
    }

    /// Returns `true` while a track is playing or paused.
    pub fn is_active(&self) -> bool {
        self.state.is_engaged()
    }

    /// Returns `true` while playback is paused.
    pub fn is_paused(&self) -> bool {
        self.state.is_paused()
    }

    /// Returns the playback position as a [`Duration`].
    pub fn position(&self) -> Duration {
        let sps = self.state.output_rate() as f64 * self.state.output_channels() as f64;
        if sps > 0.0 {
            Duration::from_secs_f64(self.state.get_samples() as f64 / sps)
        } else {
            Duration::ZERO
        }
    }

    /// Playable duration of the current track, excluding decoder delay/padding.
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.state.get_duration_secs())
    }

    /// Returns the position as a raw sample count.
    ///
    /// The unit is **interleaved samples at the current output rate** — each
    /// channel counted separately, the same unit the sample tap delivers.
    /// Shares its unit with [`duration_samples`](Self::duration_samples), so
    /// `position_samples() as f64 / duration_samples() as f64` is the progress
    /// fraction. Divide by `sample_rate() * channels()` for seconds, or by
    /// `channels()` for per-channel frames.
    ///
    /// Tracks the current output device, so the raw value rescales after a
    /// device change (as does `duration_samples`, keeping the ratio stable).
    pub fn position_samples(&self) -> u64 {
        self.state.get_samples()
    }

    /// Playable duration as a raw sample count, in the same unit as
    /// [`position_samples`](Self::position_samples) — interleaved samples at
    /// the current output rate. `0` when no track is loaded.
    pub fn duration_samples(&self) -> u64 {
        let sps = self.state.output_rate() as f64 * self.state.output_channels() as f64;
        (self.state.get_duration_secs() * sps) as u64
    }

    /// Live output sample rate. Stays current across device rebuilds.
    pub fn sample_rate(&self) -> u32 {
        self.state.output_rate()
    }

    /// Number of interleaved channels in the audio output.
    /// Stays current across device rebuilds.
    pub fn channels(&self) -> usize {
        self.state.output_channels()
    }

    /// Dispatch a command, surfacing a dead engine to the caller. Used by
    /// `play`, where "couldn't reach the engine" is worth reporting.
    fn send(&self, cmd: VoxCommand) -> Result<()> {
        self.commands.send(cmd).map_err(|_| VoxError::ChannelClosed)
    }

    /// Fire-and-forget dispatch for state commands whose only failure mode is
    /// a dead engine — unreachable while `Vox` is alive, so nothing to report.
    fn dispatch(&self, cmd: VoxCommand) {
        let _ = self.commands.send(cmd);
    }
}

impl Drop for Vox {
    fn drop(&mut self) {
        self.state.set_shutdown(); // unblock busy loops first
        let _ = self.commands.send(VoxCommand::Shutdown);
        let _ = self.output_ctrl.send(OutputControl::Shutdown);
        for handle in &mut self.threads {
            if let Some(h) = handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{thread, time::Instant};

    const BAD_PATH: &str = "tests/test_suite/";
    const NONEXISTENT_FILE: &str = "tests/test_suite/nonexistant.flac";
    const TEXT_FILE: &str = "tests/test_suite/invalid_filetype.txt";
    const LEGAL_FILE: &str = "tests/test_suite/Preludes, Op. 28 - No. 16 'Hades'.mp3";

    fn fresh_vox() -> (Vox, VoxEvents) {
        Vox::new().unwrap()
    }

    fn await_event(events: &VoxEvents) -> Option<VoxEvent> {
        events.recv_timeout(Duration::from_millis(500))
    }

    /// Like `await_event`, but skips watchdog `DeviceChanged` events, which can
    /// fire spuriously under the test audio backend (e.g. WSLg) and otherwise
    /// race the events a test actually cares about.
    fn await_event_ignoring_device(events: &VoxEvents) -> Option<VoxEvent> {
        loop {
            match await_event(events) {
                Some(VoxEvent::DeviceChanged { .. }) => continue,
                other => return other,
            }
        }
    }

    /// Wait until `position()` lands near `target` (i.e. the worker processed the
    /// seek), or time out. Polling on "position changed" alone is racy: normal
    /// playback also advances position, so a forward seek can otherwise return a
    /// mid-playback value before the seek lands. Gating on target proximity — and
    /// the same 0.1s window the callers assert with — avoids that.
    fn await_seek(v: &Vox, target: f64) -> f64 {
        let deadline = Instant::now() + Duration::from_millis(2000);
        loop {
            let pos = v.position().as_secs_f64();
            if (pos - target).abs() < 0.1 || Instant::now() > deadline {
                return pos;
            }
            thread::sleep(Duration::from_micros(500));
        }
    }

    #[test]
    fn passed_directory() {
        let (v, _e) = fresh_vox();
        let res = v.play(BAD_PATH);

        assert_eq!(res, Err(VoxError::FileOpen(BAD_PATH.to_string())));
    }

    #[test]
    fn nonexistent_file() {
        let (v, _e) = fresh_vox();
        let res = v.play(NONEXISTENT_FILE);
        assert_eq!(res, Err(VoxError::FileOpen(NONEXISTENT_FILE.to_string())));
    }

    #[test]
    fn text_file() {
        let (v, events) = fresh_vox();
        let res = v.play(TEXT_FILE);
        // The file was opened successfully
        assert_eq!(res, Ok(()));

        let event = await_event_ignoring_device(&events);
        // File was not decoded
        assert!(
            matches!(
                event,
                Some(VoxEvent::Error {
                    error: VoxError::Decoder(_),
                    recoverable: true
                })
            ),
            "expected recoverable decode error, got {event:?}"
        );
    }

    #[test]
    fn empty_path() {
        let (v, _e) = fresh_vox();
        let res = v.play("");
        assert_eq!(res, Err(VoxError::FileOpen("".to_string())));
    }

    #[test]
    fn legal_file() {
        let (v, events) = fresh_vox();
        let res = v.play(LEGAL_FILE);
        assert_eq!(res, Ok(()));

        let event = await_event_ignoring_device(&events);
        assert!(
            matches!(event, Some(VoxEvent::TrackStarted { .. })),
            "expected TrackStarted, got {event:?}"
        );
    }

    #[test]
    fn pause_and_resume_events() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        v.pause();
        let event = await_event_ignoring_device(&events);
        assert!(matches!(
            event,
            Some(VoxEvent::StateChanged { paused: true })
        ));

        v.resume();
        let event = await_event_ignoring_device(&events);
        assert!(matches!(
            event,
            Some(VoxEvent::StateChanged { paused: false })
        ));
    }

    #[test]
    fn stop_emits_track_ended() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        v.stop();
        let event = await_event_ignoring_device(&events);
        assert!(
            matches!(
                event,
                Some(VoxEvent::TrackEnded {
                    reason: EndReason::Interrupted,
                    ..
                })
            ),
            "expected TrackEnded(Interrupted), got {event:?}"
        );
    }

    #[test]
    fn set_next_valid_file() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        v.set_next(LEGAL_FILE).unwrap();
        let event = await_event_ignoring_device(&events);
        assert!(
            matches!(event, Some(VoxEvent::NextReady { .. })),
            "expected NextReady, got {event:?}"
        );
    }

    #[test]
    fn set_next_when_idle_errors() {
        let (v, _e) = fresh_vox();
        // Nothing playing → set_next has no track to queue after.
        assert_eq!(v.set_next(LEGAL_FILE), Err(VoxError::NotActive));
    }

    #[test]
    fn set_next_invalid_file() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        v.set_next("tests/test_suite/invalid_filetype.txt").unwrap();
        let event = await_event_ignoring_device(&events);
        assert!(
            matches!(
                event,
                Some(VoxEvent::Error {
                    error: VoxError::Decoder(_),
                    recoverable: true
                })
            ),
            "expected recoverable Decoder error, got {event:?}"
        );
    }

    #[test]
    fn clear_next_suppresses_gapless() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        v.set_next(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard NextReady

        v.clear_next();

        // Seek past end — should end the track without a gapless transition.
        let dur = v.duration();
        v.seek_to(dur.as_secs_f64() + 1.0);
        let event = await_event_ignoring_device(&events);
        assert!(
            matches!(
                event,
                Some(VoxEvent::TrackEnded {
                    reason: EndReason::EndOfStream,
                    ..
                })
            ),
            "expected TrackEnded(EndOfStream), got {event:?}"
        );

        // Stopped fires after TrackEnded
        let stop = await_event_ignoring_device(&events);
        assert!(
            matches!(stop, Some(VoxEvent::Stopped)),
            "expected Stopped, got {stop:?}"
        );

        // No gapless transition: drain any remaining events (a watchdog rebind
        // may emit DeviceChanged) and assert none is a TrackStarted.
        loop {
            match await_event_ignoring_device(&events) {
                Some(VoxEvent::TrackStarted { .. }) => panic!("unexpected gapless transition"),
                Some(_) => continue,
                None => break,
            }
        }
        assert!(!v.is_active())
    }

    #[test]
    fn seek_past_end_triggers_gapless() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        v.set_next(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard NextReady

        let dur = v.duration();
        v.seek_to(dur.as_secs_f64() + 1.0);

        let event = await_event_ignoring_device(&events);
        assert!(
            matches!(
                event,
                Some(VoxEvent::TrackEnded {
                    reason: EndReason::EndOfStream,
                    ..
                })
            ),
            "expected TrackEnded(EndOfStream), got {event:?}"
        );

        let event = await_event_ignoring_device(&events);
        assert!(
            matches!(
                event,
                Some(VoxEvent::TrackStarted {
                    reason: StartReason::Gapless,
                    ..
                })
            ),
            "expected TrackStarted(Gapless), got {event:?}"
        );
    }

    #[test]
    fn set_next_then_seek_past_end_in_one_batch_is_gapless() {
        // Both commands land in the same worker batch: the queue must be applied
        // before the seek, or the track ends with nothing to hand off to.
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // TrackStarted
        thread::sleep(Duration::from_millis(300)); // worker parked in a full-ring push
        v.set_next(LEGAL_FILE).unwrap();
        v.seek_to(v.duration().as_secs_f64() + 1.0);

        let seq: Vec<_> = (0..3).map(|_| await_event_ignoring_device(&events)).collect();
        assert!(
            matches!(
                seq.as_slice(),
                [
                    Some(VoxEvent::NextReady { .. }),
                    Some(VoxEvent::TrackEnded { reason: EndReason::EndOfStream, .. }),
                    Some(VoxEvent::TrackStarted { reason: StartReason::Gapless, .. }),
                ]
            ),
            "got {seq:?}"
        );
    }

    #[test]
    fn seek_forward_5s() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        v.seek_to(5.0);
        let pos = await_seek(&v, 5.0);

        assert!(
            (4.9..5.1).contains(&pos),
            "expected position near 5.0, got {pos}"
        );
    }

    #[test]
    fn seek_negative_clamps_to_zero() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        v.seek_to(-5.0);
        let pos = await_seek(&v, 0.0);

        assert!(
            (0.0..0.1).contains(&pos),
            "expected position near 0.0, got {pos}"
        );
    }

    #[test]
    fn seek_relative_negative() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        // Start at position 0, seek relative by a negative amount → clamps to 0.
        v.seek_relative(-10.0);
        let pos = await_seek(&v, 0.0);

        assert!(
            (0.0..0.1).contains(&pos),
            "expected position near 0.0 after negative relative seek, got {pos}"
        );
    }

    #[test]
    fn seek_past_end_no_next() {
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // discard TrackStarted

        let dur = v.duration();
        v.seek_to(dur.as_secs_f64() + 10.0);

        let event = await_event_ignoring_device(&events);
        assert!(
            matches!(
                event,
                Some(VoxEvent::TrackEnded {
                    reason: EndReason::EndOfStream,
                    ..
                })
            ),
            "expected TrackEnded(EndOfStream), got {event:?}"
        );

        // No next track → stop_playback, no TrackStarted (gapless).
        // Drain a few events (watchdog may emit DeviceChanged).
        loop {
            match await_event_ignoring_device(&events) {
                Some(VoxEvent::TrackStarted { .. }) => panic!("unexpected gapless transition"),
                Some(_) => continue,
                None => break,
            }
        }
    }

    #[test]
    fn monster_command_sequence() {
        let (v, events) = fresh_vox();

        // 1. Play
        v.play(LEGAL_FILE).unwrap();
        let e = await_event_ignoring_device(&events);
        assert!(matches!(e, Some(VoxEvent::TrackStarted { .. })));

        // 2. Pause
        v.pause();
        let e = await_event_ignoring_device(&events);
        assert!(matches!(e, Some(VoxEvent::StateChanged { paused: true })));

        // 3. Seek to 2 s while paused
        v.seek_to(12.0);
        let pos = await_seek(&v, 12.0);
        assert!(
            (11.9..12.1).contains(&pos),
            "seek after pause: expected ~12.0, got {pos}"
        );

        // 4. Queue next
        v.set_next(LEGAL_FILE).unwrap();
        let e = await_event_ignoring_device(&events);
        assert!(matches!(e, Some(VoxEvent::NextReady { .. })));

        // 5. Resume
        v.resume();
        let e = await_event_ignoring_device(&events);
        assert!(matches!(e, Some(VoxEvent::StateChanged { paused: false })));

        // 6. Relative seek back by 4 s (from ~12 → ~8)
        v.seek_relative(-4.0);
        let pos = await_seek(&v, 8.0);
        assert!(
            (7.9..8.2).contains(&pos),
            "second seek: expected ~8.0, got {pos}"
        );
    }

    #[test]
    fn natural_eos_plays_out_the_tail() {
        // At natural end of stream, TrackEnded must not fire until the ring's
        // buffered tail has played out — previously stop_playback deactivated
        // immediately and the callback's stopped-state drain discarded up to
        // buffer_ms (~150ms) of real audio.
        let (v, events) = fresh_vox();
        let started = Instant::now();
        v.play("tests/test_suite/sine.flac").unwrap();

        let e = await_event_ignoring_device(&events);
        assert!(matches!(e, Some(VoxEvent::TrackStarted { .. })));
        let duration = v.duration().as_secs_f64();
        assert!(duration > 0.5, "fixture too short to measure: {duration}");

        loop {
            match events.recv_timeout(Duration::from_secs(10)) {
                // A rebind legitimately bails the playout wait — skip the run.
                Some(VoxEvent::DeviceChanged { .. }) => return,
                Some(VoxEvent::TrackEnded {
                    reason: EndReason::EndOfStream,
                    ..
                }) => break,
                Some(_) => continue,
                None => panic!("no TrackEnded within timeout"),
            }
        }
        let elapsed = started.elapsed().as_secs_f64();
        assert!(
            elapsed >= duration - 0.05,
            "TrackEnded fired {elapsed:.3}s after play; duration is {duration:.3}s — tail was cut"
        );
    }

    /// A truncated copy of `sine.flac`: it opens fine (STREAMINFO is intact, so its
    /// reported duration is the full ~2 s) but decodes well short of that, so a
    /// full playthrough triggers end-of-track duration reconciliation down to
    /// ~0.84 s. Unique path per `tag` so parallel tests don't clash.
    fn truncated_flac(tag: &str) -> std::path::PathBuf {
        let full = std::fs::read("tests/test_suite/sine.flac").unwrap();
        let cut = full.len() * 60 / 100;
        let path = std::env::temp_dir().join(format!("voxio_trunc_{tag}.flac"));
        std::fs::write(&path, &full[..cut]).unwrap();
        path
    }

    /// Drain the engine to idle, reporting whether any `DeviceChanged` (stream
    /// rebind) was observed along the way. A rebind re-seeks to hold position,
    /// which sets the same `seeked` flag a user seek does and so legitimately
    /// suppresses end-of-track duration reconciliation. The WSLg test backend
    /// emits spurious rebinds, so reconcile-must-fire assertions skip when one is
    /// seen — on a stable backend none fire and the assertion holds.
    fn drain_to_idle_watching_rebinds(v: &Vox, events: &VoxEvents) -> bool {
        let mut rebound = false;
        let start = Instant::now();
        while !v.is_active() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(5));
        }
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            while let Some(e) = events.try_recv() {
                if matches!(e, VoxEvent::DeviceChanged { .. }) {
                    rebound = true;
                }
            }
            if !v.is_active() || Instant::now() > deadline {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        rebound
    }

    #[test]
    fn truncated_track_resolves_duration() {
        // A track that decodes short of its reported length should have its
        // duration reconciled downward when it ends.
        let (v, events) = fresh_vox();
        let path = truncated_flac("resolve");
        v.play(path.to_str().unwrap()).unwrap();

        if drain_to_idle_watching_rebinds(&v, &events) {
            return; // a rebind re-seeked and correctly suppressed reconciliation
        }
        let resolved = v.duration().as_secs_f64();
        assert!(
            resolved < 1.5,
            "duration should reconcile below the 2s estimate, got {resolved}"
        );
    }

    #[test]
    fn seek_suppresses_duration_reconcile() {
        // A seek invalidates the frames-decoded tally, so end-of-track
        // reconciliation must be skipped — the reported duration must stand rather
        // than be overwritten with a partial value. (Robust regardless of rebinds:
        // both a user seek and a rebind-seek suppress, so the duration stays ~2s.)
        let (v, events) = fresh_vox();
        let path = truncated_flac("seek_suppress");
        v.play(path.to_str().unwrap()).unwrap();
        await_event_ignoring_device(&events); // TrackStarted

        v.seek_to(0.3);
        await_seek(&v, 0.3);
        drain_to_idle_watching_rebinds(&v, &events);

        let reported = v.duration().as_secs_f64();
        assert!(
            (1.5..2.5).contains(&reported),
            "a seek must suppress reconciliation; duration should remain ~2s, got {reported}"
        );
    }

    #[test]
    fn seek_queued_before_play_does_not_carry_over() {
        // A seek on the old track coalesced into the same batch as a play must
        // not be applied to the new track.
        let (v, events) = fresh_vox();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events);
        // Let the ring fill so the worker sits in a blocking push, where both
        // commands queue up and land in one batch.
        thread::sleep(Duration::from_millis(300));
        v.seek_to(40.0);
        v.play("tests/test_suite/part2.mp3").unwrap();
        thread::sleep(Duration::from_millis(300));
        let pos = v.position().as_secs_f64();
        assert!(
            pos < 2.0,
            "new track started at {pos:.2}s, inherited the seek"
        );
    }

    #[test]
    fn small_buffer_seek_keeps_playing() {
        // A ring smaller than the seek prefill used to make prefill decode and
        // discard the rest of the track, ending it on every seek.
        let (v, events) = Vox::new_with_config(VoxConfig {
            buffer_ms: 10,
            ..Default::default()
        })
        .unwrap();
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events);
        v.seek_to(30.0);
        thread::sleep(Duration::from_millis(400));
        assert!(v.is_active(), "seek ended playback");
        let pos = v.position().as_secs_f64();
        // Loose: coarse seeks land a little early, and a 10 ms ring underruns on
        // slow backends (position counts only real audio).
        assert!(
            (29.5..31.0).contains(&pos),
            "position {pos:.2}s after seek to 30"
        );
    }

    #[test]
    fn gapless_after_seek_resolves_next_duration() {
        // The `seeked` flag lives on the worker, not the decoder. A seek on the
        // first track must not leak into the gapless handoff, or the next track's
        // reconciliation would be wrongly suppressed. Seeking past the end of the
        // first track both sets the flag and triggers the handoff; the truncated
        // next track must then still reconcile its own (shorter) duration.
        let (v, events) = fresh_vox();
        let b = truncated_flac("gapless_next");
        v.play(LEGAL_FILE).unwrap();
        await_event_ignoring_device(&events); // TrackStarted(Play)

        v.set_next(b.to_str().unwrap()).unwrap();
        await_event_ignoring_device(&events); // NextReady

        let dur = v.duration();
        v.seek_to(dur.as_secs_f64() + 1.0); // sets `seeked`, triggers gapless handoff

        if drain_to_idle_watching_rebinds(&v, &events) {
            return; // a rebind re-seeked the next track and suppressed reconcile
        }
        let resolved = v.duration().as_secs_f64();
        assert!(
            resolved < 1.5,
            "next track must reconcile after a seek-triggered gapless handoff \
             (seeked flag must reset); duration is {resolved}"
        );
    }

    #[test]
    fn active_throughout_stop_then_play() {
        let (v, _e) = fresh_vox();
        for _ in 0..5 {
            v.play(LEGAL_FILE).unwrap();
            thread::sleep(Duration::from_millis(60));
            v.stop();
            v.play(LEGAL_FILE).unwrap();
            let until = Instant::now() + Duration::from_millis(100);
            while Instant::now() < until {
                assert!(v.is_active(), "went inactive with a play queued");
            }
        }
        v.stop();
        thread::sleep(Duration::from_millis(100));
        assert!(!v.is_active(), "every play settled");
    }

    #[test]
    fn seek_past_a_short_estimate_keeps_playing() {
        // Estimated at a few seconds, really 10 s long.
        let (v, _e) = fresh_vox();
        v.play("tests/test_suite/headerless_vbr.mp3").unwrap();
        v.seek_to(7.0);
        let pos = await_seek(&v, 7.0);
        assert!((pos - 7.0).abs() < 0.1, "position {pos}");
        assert!(v.is_active());
        let deadline = Instant::now() + Duration::from_secs(2);
        while v.duration().as_secs_f64() < 9.5 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!((v.duration().as_secs_f64() - 10.0).abs() < 0.2, "scan corrects it");
    }

    #[test]
    fn zero_watchdog_tick_still_shuts_down() {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let config = VoxConfig {
                watchdog_tick: Duration::ZERO,
                ..Default::default()
            };
            drop(Vox::new_with_config(config).unwrap());
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_secs(3)).is_ok(), "drop hung");
    }
}
