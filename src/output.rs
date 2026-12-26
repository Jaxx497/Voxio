use crate::{
    error::{Result, VoxError},
    event::{RebindReason, VoxEvent},
    state::SharedState,
    tap::{self, TapReader},
};
use cpal::{
    ErrorKind, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use crossbeam_channel::{Receiver, Sender};
use rtrb::{Producer, RingBuffer};
use std::{
    cell::Cell,
    panic::{self, AssertUnwindSafe},
    sync::{Arc, Once},
    thread::{self, JoinHandle},
    time::Duration,
};

/// Fade-in whenever audio resumes (play, resume, seek, rebuild, underrun).
const FADE_IN_MS: f32 = 30.0;
/// Fade-out whenever audio stops (pause, seek, stop, skip), taken from audio
/// already in the ring; a seek's drain/ack waits for it. Longer than a bass
/// cycle: cutting low end faster than that thumps even with a smooth curve.
const FADE_OUT_MS: f32 = 20.0;
/// Where soft clipping starts (≈ -0.45 dBFS). Below it samples pass untouched.
const SOFT_KNEE: f32 = 0.95;
/// One-pole smoothing time for volume changes. Long enough that a slider drag
/// can't click, short enough to feel responsive.
const VOLUME_RAMP_MS: f32 = 15.0;
/// Retry backoff while the device is lost: start fast (a changed device usually
/// settles in a few hundred ms), double up to a gentle cap (don't hammer
/// enumeration when it's truly gone).
const REBUILD_RETRY_MIN: Duration = Duration::from_millis(50);
const REBUILD_RETRY_MAX: Duration = Duration::from_millis(300);

pub(crate) enum OutputControl {
    Rebuild(RebindReason),
    Shutdown,
}

/// Handoff from supervisor → worker when the stream (re)builds.
pub(crate) struct AudioBinding {
    pub producer: Producer<f32>,
    pub output_rate: u32,
    pub output_channels: usize,
}

struct StreamInfo {
    name: String,
    sample_rate: u32,
    channels: usize,
}

/// Owns the cpal stream for the engine's lifetime, rebuilding it on demand.
pub(crate) fn spawn(
    state: Arc<SharedState>,
    ctrl: Receiver<OutputControl>,
    ctrl_tx: Sender<OutputControl>,
    events: Sender<VoxEvent>,
    bindings: Sender<AudioBinding>,
    taps: Sender<TapReader>,
    init: Sender<Result<()>>,
    buffer_ms: usize,
    tap_capacity: usize,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let (stream, info) =
            match install_caught(&state, &ctrl_tx, &bindings, &taps, buffer_ms, tap_capacity) {
                Ok(built) => built,
                Err(e) => {
                    let _ = init.send(Err(e));
                    return;
                }
            };
        let _ = init.send(Ok(()));

        let mut current = Some(stream); // held only to keep the stream alive
        let mut name = info.name;

        while let Ok(msg) = ctrl.recv() {
            let OutputControl::Rebuild(reason) = msg else {
                drop(current.take());
                return;
            };

            state.set_rebuilding(true);
            drop(current.take()); // drop old stream first; cpal joins its audio thread

            // Drain duplicate Rebuilds queued by the old stream's error callback
            // (it can fire repeatedly before the join completes). Stop at, never
            // drop, Shutdown — else teardown hangs.
            while let Ok(msg) = ctrl.try_recv() {
                if let OutputControl::Shutdown = msg {
                    return;
                }
            }

            let mut last_err: Option<String> = None;
            let mut backoff = REBUILD_RETRY_MIN;
            loop {
                match install_caught(&state, &ctrl_tx, &bindings, &taps, buffer_ms, tap_capacity) {
                    Ok((stream, info)) => {
                        state.set_rebuilding(false);
                        let _ = events.try_send(VoxEvent::DeviceChanged {
                            name: info.name.clone(),
                            sample_rate: info.sample_rate,
                            channels: info.channels,
                            reason,
                        });
                        name = info.name;
                        current = Some(stream);
                        break;
                    }
                    Err(e) => {
                        // Once per distinct reason (re-announce on change), not per
                        // retry — surfaces a shifting failure without spamming.
                        let msg = e.to_string();
                        if last_err.as_deref() != Some(msg.as_str()) {
                            let _ = events.try_send(VoxEvent::DeviceLost {
                                name: name.clone(),
                                error: msg.clone(),
                            });
                            last_err = Some(msg);
                        }
                        if let Ok(OutputControl::Shutdown) = ctrl.recv_timeout(backoff) {
                            return;
                        }
                        backoff = (backoff * 2).min(REBUILD_RETRY_MAX);
                    }
                }
            }
        }

        // Control channel closed without a Shutdown (all senders dropped).
        drop(current.take());
    })
}

thread_local! {
    /// Is this thread inside [`quietly`]?
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// Run `f`, catching panics without printing them.
///
/// cpal still `.unwrap()`s some WASAPI calls — endpoint enumeration, `GetId`, the
/// property store, `CreateEvent` — which fail once the device is gone.
/// `catch_unwind` stops the crash but the hook still prints the backtrace first,
/// so the first call wraps the host app's hook in one that skips this thread
/// while it is in here; every other thread's panics still reach the app's hook.
/// (Teardown needs no such guard: cpal 0.18.2 made `Stream`'s `drop`, `play`, and
/// `pause` panic-free on a lost device.)
pub(crate) fn quietly<R>(f: impl FnOnce() -> R) -> thread::Result<R> {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let prev = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if !QUIET.get() {
                prev(info);
            }
        }));
    });
    QUIET.set(true);
    let result = panic::catch_unwind(AssertUnwindSafe(f));
    QUIET.set(false);
    result
}

/// `install`, but a cpal stream-setup panic (it `.unwrap()`s WASAPI calls that fail
/// once the device is gone) becomes a recoverable error — otherwise it unwinds the
/// supervisor and ends all recovery. A caught panic just retries like any failed build.
fn install_caught(
    state: &Arc<SharedState>,
    ctrl_tx: &Sender<OutputControl>,
    bindings: &Sender<AudioBinding>,
    taps: &Sender<TapReader>,
    buffer_ms: usize,
    tap_capacity: usize,
) -> Result<(Stream, StreamInfo)> {
    quietly(|| install(state, ctrl_tx, bindings, taps, buffer_ms, tap_capacity)).unwrap_or_else(
        |_| {
            Err(VoxError::Device(
                "stream setup panicked (device lost)".into(),
            ))
        },
    )
}

/// Raised-cosine fade gain for phase `p` in [0, 1]: flat at both ends, so the
/// ramp has no corners to tick, unlike a linear fade. Exactly 1 when done, so
/// steady playback stays bit-identical.
#[inline]
fn fade_curve(p: f32) -> f32 {
    if p >= 1.0 {
        return 1.0;
    }
    0.5 - 0.5 * (std::f32::consts::PI * p).cos()
}

/// Soft clip: identity up to [`SOFT_KNEE`], then a tanh curve that meets it with
/// matching slope and approaches ±1. Peaks that would hard-clip — resampler
/// overshoot on hot masters, decoder overshoot, volume boost — round off
/// instead of cracking.
///
/// ponytail: memoryless curve, so a heavily boosted signal still distorts (just
/// smoothly); a look-ahead limiter is the upgrade if that ever matters.
#[inline]
fn soft_clip(x: f32) -> f32 {
    let a = x.abs();
    if a <= SOFT_KNEE {
        return x;
    }
    let room = 1.0 - SOFT_KNEE;
    (SOFT_KNEE + room * ((a - SOFT_KNEE) / room).tanh()).copysign(x)
}

/// Does this stream error mean the stream is dead and needs rebuilding?
///
/// A rebuild costs an audible gap, so only kinds that actually invalidate the
/// stream earn one. The exceptions all leave a working stream behind:
///
/// - `Xrun` — a glitch the backend already recovered from (ALSA re-`prepare()`s
///   the PCM before handing us the error). cpal 0.18.2 started reporting these
///   on CoreAudio, WASAPI capture, PipeWire, and AAudio as well, so rebuilding
///   on them would now tear the device down on every load spike.
/// - `DeviceChanged` — cpal rerouted the stream itself; it is still running.
/// - `RealtimeDenied` — advisory: scheduling promotion was refused, playback
///   continues (possibly glitchier).
///
/// Unknown kinds rebuild, matching the old blanket behaviour. If one of the
/// exceptions above really did kill the stream, the watchdog's zombie detection
/// still catches the stalled callback and rebuilds.
fn is_stream_fatal(kind: ErrorKind) -> bool {
    !matches!(
        kind,
        ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied
    )
}

/// Resolve the system default output to a *concrete* enumerated device.
///
/// On Windows, cpal's `default_output_device()` is a virtual handle that activates via
/// `ActivateAudioInterfaceAsync` — MTA-only, so it fails with `RPC_E_CHANGED_MODE` on
/// cpal's STA threads and breaks rebuilds. A concrete enumerated device activates via
/// STA-safe `IMMDevice::Activate`. We match the default by id; the watchdog covers
/// default changes, so we don't need cpal's auto-rerouting. Falls back to the default.
fn default_output_concrete(host: &cpal::Host) -> Result<cpal::Device> {
    let default = host
        .default_output_device()
        .ok_or_else(|| VoxError::Device("no output device".into()))?;

    let default_id = default.id().ok().map(|d| d.id().to_string());
    if let Some(id) = default_id.as_deref()
        && let Ok(devices) = host.output_devices()
    {
        for d in devices {
            if d.id().ok().map(|x| x.id().to_string()).as_deref() == Some(id) {
                return Ok(d);
            }
        }
    }
    Ok(default)
}

/// Build and start a stream, then ship the fresh ring buffer and tap to their owners.
fn install(
    state: &Arc<SharedState>,
    ctrl_tx: &Sender<OutputControl>,
    bindings: &Sender<AudioBinding>,
    taps: &Sender<TapReader>,
    buffer_ms: usize,
    tap_capacity: usize,
) -> Result<(Stream, StreamInfo)> {
    let (stream, binding, tap, info) = build_stream(state, ctrl_tx, buffer_ms, tap_capacity)?;
    state.set_output_format(info.sample_rate, info.channels);
    state.bump_rebuild_generation(); // lets the watchdog re-baseline post-rebuild
    let _ = taps.send(tap);
    let _ = bindings.send(binding);
    Ok((stream, info))
}

fn build_stream(
    state: &Arc<SharedState>,
    ctrl_tx: &Sender<OutputControl>,
    buffer_ms: usize,
    tap_capacity: usize,
) -> Result<(Stream, AudioBinding, TapReader, StreamInfo)> {
    // Fresh host per (re)build: a reused host can keep handing back a stale device
    // snapshot, leaving the retry loop unable to recover. A fresh one re-enumerates.
    let host = cpal::default_host();
    let device = default_output_concrete(&host)?;

    let name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "<unknown>".into());

    let config = device
        .default_output_config()
        .map_err(|e| VoxError::Device(e.to_string()))?;

    let output_rate = config.sample_rate();
    let output_channels = config.channels() as usize;
    let stream_config: StreamConfig = config.into();

    let buffer_size = output_rate as usize * output_channels * buffer_ms / 1000;
    let (producer, mut consumer) = RingBuffer::<f32>::new(buffer_size);
    let (mut tap_writer, tap_reader) = tap::new_tap(tap_capacity);

    let cb_state = Arc::clone(state);
    let err_ctrl = ctrl_tx.clone();
    // Fade phase, 0 = silent, 1 = full: rises while playing, falls while not,
    // so a fade reversed midway (pause → resume) never steps. A fresh stream
    // starts silent and fades in, like any other return to playback.
    let mut fade: f32 = 0.0;
    let fade_in_step = 1000.0 / (output_rate as f32 * FADE_IN_MS);
    let fade_out_step = 1000.0 / (output_rate as f32 * FADE_OUT_MS);
    // Samples ever read from this ring (drains included) — the same index the
    // worker counts writes in, so a gapless boundary lands on the exact sample.
    let mut read_total: u64 = 0;

    // Per-sample one-pole toward the live target gain. Seed from the current
    // volume so a rebuild mid-playback doesn't ramp up from silence.
    let vol_coeff = 1.0 - (-1.0 / (output_rate as f32 * VOLUME_RAMP_MS / 1000.0)).exp();
    let mut current_gain = state.volume_gain();

    let stream = device
        .build_output_stream(
            stream_config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                cb_state.bump_callback(); // heartbeat for the watchdog

                let is_seeking = cb_state.is_seeking();
                let is_rebuilding = cb_state.is_rebuilding();
                let stopped = !cb_state.is_active();
                let is_inactive = cb_state.is_paused() || stopped || is_seeking || is_rebuilding;

                let target_gain = cb_state.volume_gain();

                if is_inactive {
                    data.fill(0.0);
                    // Leaving playback: ramp out over audio already queued
                    // rather than cutting mid-waveform (the click on pause, seek,
                    // stop, and skip).
                    if fade > 0.0 {
                        let frames = (consumer.slots() / output_channels)
                            .min(data.len() / output_channels)
                            .min((fade / fade_out_step).ceil() as usize);
                        let n = frames * output_channels;
                        if n > 0
                            && let Ok(chunk) = consumer.read_chunk(n)
                        {
                            let (first, second) = chunk.as_slices();
                            let mut env = 0.0;
                            for (i, &s) in first.iter().chain(second.iter()).enumerate() {
                                if i % output_channels == 0 {
                                    fade = (fade - fade_out_step).max(0.0);
                                    env = fade_curve(fade);
                                    current_gain += (target_gain - current_gain) * vol_coeff;
                                }
                                data[i] = soft_clip(s * env * current_gain);
                            }
                            chunk.commit_all();
                            read_total += n as u64;
                            // A pause keeps its place, so those samples were heard;
                            // seek/stop/rebuild reposition (or end) anyway.
                            if !(is_seeking || is_rebuilding || stopped) {
                                match cb_state.cross_handoff(read_total) {
                                    Some(into_next) => cb_state.set_samples(into_next),
                                    None => cb_state.add_samples(n as u64),
                                }
                            }
                        }
                        if consumer.slots() < output_channels {
                            fade = 0.0; // nothing left to ramp
                        }
                    }
                    // Drain and ack only once the fade-out has played.
                    if fade == 0.0 && (is_seeking || is_rebuilding || stopped) {
                        let epoch = cb_state.seek_epoch();
                        if !is_seeking || !cb_state.seek_acked() {
                            let available = consumer.slots();
                            if available > 0
                                && let Ok(chunk) = consumer.read_chunk(available)
                            {
                                chunk.commit_all();
                                read_total += available as u64;
                            }
                        }
                        cb_state.ack_seek(epoch);
                    }
                    tap_writer.push(data);
                    return;
                }

                // Whole frames only: a frame the worker is mid-way through
                // writing stays queued, so channels never swap.
                let available = consumer.slots();
                let to_read = available.min(data.len()) / output_channels * output_channels;
                if to_read > 0
                    && let Ok(chunk) = consumer.read_chunk(to_read)
                {
                    let (first, second) = chunk.as_slices();
                    let mut env = fade_curve(fade);
                    for (i, &s) in first.iter().chain(second.iter()).enumerate() {
                        if i % output_channels == 0 {
                            if fade < 1.0 {
                                fade = (fade + fade_in_step).min(1.0);
                                env = fade_curve(fade);
                            }
                            current_gain += (target_gain - current_gain) * vol_coeff;
                        }
                        data[i] = soft_clip(s * env * current_gain);
                    }
                    chunk.commit_all();
                }
                data[to_read..].fill(0.0);
                read_total += to_read as u64;
                if to_read < data.len() {
                    // Underrun (or the end of the last track): whatever comes
                    // next fades in instead of starting mid-waveform.
                    fade = 0.0;
                }

                // Past a gapless boundary, position restarts at the next track's
                // samples read so far; until then it keeps counting the old tail.
                match cb_state.cross_handoff(read_total) {
                    Some(into_next) => cb_state.set_samples(into_next),
                    None if to_read > 0 => cb_state.add_samples(to_read as u64),
                    None => {}
                }

                tap_writer.push(data);
            },
            // ponytail: best-effort error-path send, not RT-critical. The error
            // callback can run on cpal's audio thread; unbounded send may
            // allocate, but we only send on a stream-fatal kind, which is
            // terminal/rare. Routes hard-loss recovery directly instead of
            // flagging an atomic the watchdog polls.
            move |e: cpal::Error| {
                if is_stream_fatal(e.kind()) {
                    let _ = err_ctrl.send(OutputControl::Rebuild(RebindReason::HardLoss));
                }
            },
            None,
        )
        .map_err(|e| VoxError::Device(e.to_string()))?;
    stream.play().map_err(|e| VoxError::Device(e.to_string()))?;

    Ok((
        stream,
        AudioBinding {
            producer,
            output_rate,
            output_channels,
        },
        tap_reader,
        StreamInfo {
            name,
            sample_rate: output_rate,
            channels: output_channels,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_curve_is_smooth_and_exact_at_the_ends() {
        assert_eq!(fade_curve(0.0), 0.0);
        assert_eq!(fade_curve(1.0), 1.0);
        let pts: Vec<f32> = (0..=1000).map(|i| fade_curve(i as f32 / 1000.0)).collect();
        assert!(pts.windows(2).all(|w| w[1] >= w[0]), "monotonic");
        // Flat ends: the first and last steps are far smaller than the middle one.
        assert!(pts[1] - pts[0] < (pts[501] - pts[500]) / 100.0);
        assert!(pts[1000] - pts[999] < (pts[501] - pts[500]) / 100.0);
    }

    #[test]
    fn soft_clip_is_transparent_below_the_knee() {
        for x in [0.0f32, 0.3, -0.5, 0.9, SOFT_KNEE, -SOFT_KNEE] {
            assert_eq!(soft_clip(x), x);
        }
    }

    #[test]
    fn soft_clip_is_smooth_bounded_and_monotonic() {
        let mut prev = soft_clip(-4.0);
        let mut x = -4.0f32;
        while x <= 4.0 {
            let y = soft_clip(x);
            assert!(y.abs() <= 1.0, "{x} -> {y} exceeds full scale");
            assert!(y >= prev, "not monotonic at {x}");
            // Slope never exceeds 1: no step anywhere, including at the knee.
            assert!(y - prev <= 0.001 + 1e-6, "jump at {x}");
            prev = y;
            x += 0.001;
        }
        // Mild overshoot only rounds off a little; the old clamp flattened it.
        assert!((soft_clip(1.02) - 0.9943).abs() < 1e-4);
        assert_eq!(soft_clip(-1.02), -soft_clip(1.02));
    }

    #[test]
    fn quietly_catches_and_resets() {
        assert!(quietly(|| panic!("device gone")).is_err());
        assert!(!QUIET.get());
        assert_eq!(quietly(|| 1).unwrap(), 1);
    }

    #[test]
    fn transient_stream_errors_do_not_rebuild() {
        // The stream survives these, so tearing it down would cost an audible
        // gap for nothing. cpal 0.18.2 widened Xrun reporting to CoreAudio,
        // WASAPI, PipeWire, and AAudio, making this the common case under load.
        for kind in [
            ErrorKind::Xrun,
            ErrorKind::DeviceChanged,
            ErrorKind::RealtimeDenied,
        ] {
            assert!(!is_stream_fatal(kind), "{kind:?} should not rebuild");
        }
    }

    #[test]
    fn dead_stream_errors_rebuild() {
        for kind in [
            ErrorKind::DeviceNotAvailable,
            ErrorKind::StreamInvalidated,
            ErrorKind::DeviceBusy,
            ErrorKind::BackendError,
            ErrorKind::Other,
        ] {
            assert!(is_stream_fatal(kind), "{kind:?} should rebuild");
        }
    }
}
