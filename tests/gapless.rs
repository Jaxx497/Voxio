//! Gapless playback across every handoff path the engine has.
//!
//! Each test plays consecutive slices of one continuous 440 Hz tone and
//! captures the device-bound output (the tap) across the seams. A correct
//! handoff is indistinguishable from one uninterrupted tone, so the checks are
//! strict: no sample-to-sample step beyond the tone's own slope, no silent gap,
//! and no amplitude dip.
//!
//! The engine paths covered: no resampler, a shared running resampler, a
//! channel-count change (one filter throughout), a resampler swap (rate change),
//! native <-> resampled, a `set_next` that arrives while the current track is
//! already draining (before and after its resampler tail is flushed), short
//! tracks, several handoffs pending at once, and real encoder output for each
//! lossy codec.
//!
//! Where the resampler has to be swapped (a sample-rate change, or a track
//! queued in the last ~50 ms), timing stays exact but two filters meet cold:
//! a band-limited edge of a sample or two. These test seams fall on whole
//! output frames, where that edge is smallest; at an arbitrary cut point it
//! can reach a sizeable fraction of the signal for a sample or two.
//!
//! Run with `--test-threads=1`: every test opens the real output device.

use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use voxio::{EndReason, StartReason, TapHandle, Vox, VoxEvent, VoxEvents};

const FREQ: f32 = 440.0;
const AMP: f32 = 0.5;

/// One slice of the shared tone: `secs` long, starting `start` seconds in.
#[derive(Clone, Copy)]
struct Slice {
    rate: u32,
    channels: u16,
    start: f64,
    secs: f64,
}

fn tone_at(t: f64) -> f32 {
    AMP * (t * FREQ as f64 * std::f64::consts::TAU).sin() as f32
}

/// Write `slice` as a 16-bit WAV; every channel carries the tone.
fn write_slice(tag: &str, s: Slice) -> PathBuf {
    let frames = (s.rate as f64 * s.secs).round() as usize;
    let data_len = (frames * s.channels as usize * 2) as u32;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&s.channels.to_le_bytes());
    b.extend_from_slice(&s.rate.to_le_bytes());
    b.extend_from_slice(&(s.rate * s.channels as u32 * 2).to_le_bytes());
    b.extend_from_slice(&(s.channels * 2).to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for f in 0..frames {
        let v = (tone_at(s.start + f as f64 / s.rate as f64) * i16::MAX as f32) as i16;
        for _ in 0..s.channels {
            b.extend_from_slice(&v.to_le_bytes());
        }
    }
    let path = std::env::temp_dir().join(format!("voxio_gapless_{tag}.wav"));
    std::fs::write(&path, b).unwrap();
    path
}

/// Consecutive slices of the tone with the given formats and lengths.
fn slices(spec: &[(u32, u16, f64)]) -> Vec<Slice> {
    let mut start = 0.0;
    spec.iter()
        .map(|&(rate, channels, secs)| {
            // Snap to whole frames so the next slice starts exactly where this
            // one's last sample ends.
            let secs = (rate as f64 * secs).round() / rate as f64;
            let s = Slice {
                rate,
                channels,
                start,
                secs,
            };
            start += secs;
            s
        })
        .collect()
}

/// A fresh engine with its start-up settled: some backends (WSLg) rebind every
/// engine after the first in a process within ~100 ms of opening.
fn engine() -> (Vox, VoxEvents, TapHandle) {
    let (mut vox, events) = Vox::new().expect("engine");
    let tap = vox.take_tap().unwrap();
    thread::sleep(Duration::from_millis(300));
    while events.try_recv().is_some() {}
    (vox, events, tap)
}

/// Rates other than the device's: these always go through the resampler.
fn foreign_rates(device: u32) -> (u32, u32) {
    let mut r = [44_100, 32_000, 96_000, 22_050]
        .into_iter()
        .filter(|&r| r != device);
    (r.next().unwrap(), r.next().unwrap())
}

#[derive(Default)]
struct Capture {
    /// First output channel, from just before the first seam to the end.
    samples: Vec<f32>,
    events: Vec<VoxEvent>,
    rebound: bool,
}

/// Drain the tap's first channel and any events until `done` says stop or the
/// engine goes idle. Polls every millisecond so the tap never overflows.
fn capture(
    vox: &Vox,
    events: &VoxEvents,
    tap: &mut TapHandle,
    mut on_event: impl FnMut(&VoxEvent),
) -> Capture {
    let ch = vox.channels();
    let mut c = Capture::default();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut idle_since: Option<Instant> = None;
    loop {
        while let Some(e) = events.try_recv() {
            if matches!(e, VoxEvent::DeviceChanged { .. }) {
                c.rebound = true;
            }
            on_event(&e);
            c.events.push(e);
        }
        c.samples
            .extend(tap.latest(usize::MAX).chunks_exact(ch).map(|f| f[0]));
        if !vox.is_active() {
            // Keep a little trailing output, then stop.
            if idle_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(50) {
                break;
            }
        }
        assert!(Instant::now() < deadline, "playback never finished");
        thread::sleep(Duration::from_millis(1));
    }
    c
}

/// The output must be one unbroken tone between `from` and `to` (indices into
/// the capture, i.e. clear of the start fade-in and the end of playback).
fn assert_unbroken(name: &str, s: &[f32], rate: u32, from: usize, to: usize) {
    let s = &s[from..to];
    // A tone this loud moves at most AMP·2π·f/rate per sample; the resampler's
    // passband ripple adds a hair.
    let max_step = AMP * std::f32::consts::TAU * FREQ / rate as f32 * 1.2 + 0.01;
    let (at, worst) = s
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .enumerate()
        .fold((0, 0.0f32), |m, (i, d)| if d > m.1 { (i, d) } else { m });
    // Every full period must still reach (nearly) full amplitude: a dropout,
    // gap, or fade at the seam shows up as a period that falls short.
    let period = (rate as f32 / FREQ).ceil() as usize + 1;
    let weakest = s
        .windows(period)
        .step_by(period / 4)
        .map(|w| w.iter().fold(0.0f32, |m, v| m.max(v.abs())))
        .fold(f32::MAX, f32::min);
    assert!(
        worst <= max_step,
        "{name}: step {worst:.4} at +{at} (limit {max_step:.4})"
    );
    assert!(weakest > AMP * 0.9, "{name}: amplitude dips to {weakest:.3}");
}

/// Play `spec` slices back to back, queueing each on the previous one's
/// `TrackStarted` (the usual player pattern), and check the output is one
/// unbroken tone with every event in order.
fn assert_gapless(name: &str, spec: &[(u32, u16, f64)]) {
    let (vox, events, mut tap) = engine();
    let parts = slices(spec);
    let paths: Vec<PathBuf> = parts
        .iter()
        .enumerate()
        .map(|(i, s)| write_slice(&format!("{name}_{i}"), *s))
        .collect();

    vox.play(paths[0].to_str().unwrap()).unwrap();
    let mut queued = 1;
    let c = capture(&vox, &events, &mut tap, |e| {
        if let VoxEvent::TrackStarted { .. } = e
            && queued < paths.len()
        {
            vox.set_next(paths[queued].to_str().unwrap()).unwrap();
            queued += 1;
        }
    });
    if c.rebound {
        eprintln!("{name}: skipped, the device was rebuilt mid-test");
        return;
    }

    // Every track starts (gaplessly after the first) and ends at end of stream,
    // in order, then the engine stops.
    let lifecycle: Vec<String> = c
        .events
        .iter()
        .filter_map(|e| match e {
            VoxEvent::TrackStarted { path, reason, .. } => {
                Some(format!("start {} {reason:?}", path.display()))
            }
            VoxEvent::TrackEnded { path, reason } => {
                Some(format!("end {} {reason:?}", path.display()))
            }
            VoxEvent::Stopped => Some("stopped".into()),
            _ => None,
        })
        .collect();
    let mut want = vec![];
    for (i, p) in paths.iter().enumerate() {
        let reason = if i == 0 { StartReason::Play } else { StartReason::Gapless };
        want.push(format!("start {} {reason:?}", p.display()));
        want.push(format!("end {} {:?}", p.display(), EndReason::EndOfStream));
    }
    want.push("stopped".into());
    assert_eq!(lifecycle, want, "{name}: event sequence");

    // Skip the opening fade-in and stop before the closing fade-out.
    let rate = vox.sample_rate();
    let lead = rate as usize / 10;
    let audible = c.samples.iter().rposition(|v| v.abs() > 0.05).unwrap_or(0);
    let tail = rate as usize / 100;
    assert!(audible > lead + tail, "{name}: captured too little audio");
    assert_unbroken(name, &c.samples, rate, lead, audible - tail);
}

// ---- Format combinations ---------------------------------------------------

#[test]
fn native_rate_same_format() {
    let r = Vox::new().unwrap().0.sample_rate();
    assert_gapless("native", &[(r, 1, 0.6), (r, 1, 0.6)]);
}

#[test]
fn native_rate_channel_change() {
    let r = Vox::new().unwrap().0.sample_rate();
    assert_gapless("native_ch", &[(r, 2, 0.6), (r, 1, 0.6), (r, 2, 0.6)]);
}

#[test]
fn resampled_same_format() {
    let (a, _) = foreign_rates(Vox::new().unwrap().0.sample_rate());
    assert_gapless("rs", &[(a, 2, 0.6), (a, 2, 0.6)]);
}

#[test]
fn resampled_channel_change() {
    let (a, _) = foreign_rates(Vox::new().unwrap().0.sample_rate());
    assert_gapless("rs_ch", &[(a, 1, 0.6), (a, 2, 0.6), (a, 1, 0.6)]);
}

#[test]
fn resampled_rate_change() {
    let (a, b) = foreign_rates(Vox::new().unwrap().0.sample_rate());
    assert_gapless("rs_rate", &[(a, 2, 0.6), (b, 2, 0.6), (a, 2, 0.6)]);
}

#[test]
fn native_to_resampled_and_back() {
    let r = Vox::new().unwrap().0.sample_rate();
    let (a, _) = foreign_rates(r);
    assert_gapless("mixed", &[(r, 2, 0.6), (a, 2, 0.6), (r, 2, 0.6)]);
}

// ---- Timing edge cases -----------------------------------------------------

#[test]
fn chain_of_short_tracks() {
    // Short tracks queued the usual way (on each `TrackStarted`): every one is
    // fully decoded long before it's audible, so each handoff happens while the
    // previous track is draining.
    let (a, _) = foreign_rates(Vox::new().unwrap().0.sample_rate());
    assert_gapless(
        "short_rs",
        &[(a, 2, 0.5), (a, 2, 0.25), (a, 1, 0.25), (a, 2, 0.25), (a, 2, 0.5)],
    );
    let r = Vox::new().unwrap().0.sample_rate();
    assert_gapless(
        "short_native",
        &[(r, 2, 0.5), (r, 2, 0.25), (r, 2, 0.25), (r, 2, 0.5)],
    );
}

#[test]
fn two_handoffs_pending_at_once() {
    // B is shorter than the ring and C is queued before B is even audible, so
    // A->B and B->C are both pending: each must still announce, and reset
    // position, only when it is actually heard.
    let (vox, events, mut tap) = engine();
    let (rate, _) = foreign_rates(vox.sample_rate());
    let parts = slices(&[(rate, 2, 0.5), (rate, 2, 0.08), (rate, 2, 0.5)]);
    let paths: Vec<PathBuf> = parts
        .iter()
        .enumerate()
        .map(|(i, s)| write_slice(&format!("pending2_{i}"), *s))
        .collect();
    let [a, b, c] = [0, 1, 2].map(|i| paths[i].to_str().unwrap().to_string());

    vox.play(&a).unwrap();
    vox.set_next(&b).unwrap();
    // Queue C once A's decode has moved on to B (A's last ~150 ms are in the
    // ring), but before A has finished playing.
    let mut queued_c = false;
    let mut starts = vec![];
    let ch = vox.channels();
    let mut samples = vec![];
    let deadline = Instant::now() + Duration::from_secs(10);
    while vox.is_active() {
        assert!(Instant::now() < deadline);
        while let Some(e) = events.try_recv() {
            match e {
                VoxEvent::DeviceChanged { .. } => return,
                VoxEvent::TrackStarted { path, .. } => {
                    starts.push((path, vox.position().as_secs_f64()))
                }
                _ => {}
            }
        }
        if !queued_c && starts.len() == 1 && vox.position().as_secs_f64() >= 0.45 {
            vox.set_next(&c).unwrap();
            queued_c = true;
        }
        samples.extend(tap.latest(usize::MAX).chunks_exact(ch).map(|f| f[0]));
        thread::sleep(Duration::from_millis(1));
    }
    let names: Vec<String> = starts.iter().map(|(p, _)| p.display().to_string()).collect();
    assert_eq!(names, [a, b, c], "every track announced, in order");
    // Each announcement arrives as its track begins, with position near zero.
    for (path, pos) in &starts {
        assert!(*pos < 0.03, "{}: position {pos:.3}s at its start", path.display());
    }
    let rate = vox.sample_rate();
    let audible = samples.iter().rposition(|v| v.abs() > 0.05).unwrap();
    assert_unbroken(
        "pending2",
        &samples,
        rate,
        rate as usize / 10,
        audible - rate as usize / 100,
    );
}

/// Queue the second slice only once the first has been fully decoded and is
/// playing out of the ring, `before_end` ahead of its audible end.
fn assert_late_set_next(name: &str, rate: u32, before_end: Duration) {
    let (vox, events, mut tap) = engine();
    let parts = slices(&[(rate, 2, 1.0), (rate, 2, 0.6)]);
    let a = write_slice(&format!("{name}_a"), parts[0]);
    let b = write_slice(&format!("{name}_b"), parts[1]);
    vox.play(a.to_str().unwrap()).unwrap();

    let end = parts[0].secs - before_end.as_secs_f64();
    let mut queued = false;
    let ch = vox.channels();
    let mut samples = vec![];
    let deadline = Instant::now() + Duration::from_secs(10);
    while vox.is_active() {
        assert!(Instant::now() < deadline);
        while let Some(e) = events.try_recv() {
            if matches!(e, VoxEvent::DeviceChanged { .. }) {
                return;
            }
        }
        if !queued && vox.position().as_secs_f64() >= end {
            vox.set_next(b.to_str().unwrap()).unwrap();
            queued = true;
        }
        samples.extend(tap.latest(usize::MAX).chunks_exact(ch).map(|f| f[0]));
        thread::sleep(Duration::from_millis(1));
    }
    assert!(queued, "{name}: never reached the queue point");
    let rate = vox.sample_rate();
    let audible = samples.iter().rposition(|v| v.abs() > 0.05).unwrap();
    let lead = rate as usize / 10;
    let tail = rate as usize / 100;
    // Both slices played in full: 1.6 s of tone (less the trimmed edges).
    let heard = (audible - lead) as f64 / rate as f64;
    assert!(heard > 1.4, "{name}: only {heard:.2}s of tone — B never played");
    assert_unbroken(name, &samples, rate, lead, audible - tail);
}

#[test]
fn late_set_next_while_draining() {
    // A has finished decoding (its last ~150 ms sit in the ring) when B is
    // queued: still a seamless handoff, continuing A's resampler.
    let (a, _) = foreign_rates(Vox::new().unwrap().0.sample_rate());
    assert_late_set_next("late_rs", a, Duration::from_millis(100));
    let r = Vox::new().unwrap().0.sample_rate();
    assert_late_set_next("late_native", r, Duration::from_millis(100));
}

#[test]
fn very_late_set_next_after_flush() {
    // Within the last ~50 ms A's resampler tail has been flushed; B then gets a
    // fresh resampler and must still join without a gap.
    let (a, _) = foreign_rates(Vox::new().unwrap().0.sample_rate());
    assert_late_set_next("later_rs", a, Duration::from_millis(25));
}

#[test]
fn position_and_events_follow_the_audible_boundary() {
    // At a handoff the ring still holds the ended track's tail, so position,
    // duration, and the Ended/Started pair must wait until it has played.
    let (vox, events, mut tap) = engine();
    let r = 44_100;
    let silence = write_slice(
        "pos_a",
        Slice {
            rate: r,
            channels: 1,
            start: 0.0,
            secs: 0.8,
        },
    );
    // Overwrite with true silence: tone_at(0) starts at 0 but rises at once.
    let mut wav = std::fs::read(&silence).unwrap();
    wav[44..].fill(0);
    std::fs::write(&silence, wav).unwrap();
    let tone = write_slice(
        "pos_b",
        Slice {
            rate: r,
            channels: 1,
            start: 0.25 / FREQ as f64, // starts at the tone's peak
            secs: 1.0,
        },
    );

    vox.play(silence.to_str().unwrap()).unwrap();
    vox.set_next(tone.to_str().unwrap()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut started_at = None;
    let (heard_at, pos) = loop {
        assert!(Instant::now() < deadline, "tone never became audible");
        while let Some(e) = events.try_recv() {
            match e {
                VoxEvent::DeviceChanged { .. } => return,
                VoxEvent::TrackStarted {
                    reason: StartReason::Gapless,
                    ..
                } => started_at = Some(Instant::now()),
                _ => {}
            }
        }
        if tap.latest(usize::MAX).iter().any(|s| s.abs() > 0.01) {
            break (Instant::now(), vox.position().as_secs_f64());
        }
        thread::sleep(Duration::from_millis(1));
    };
    assert!(pos < 0.06, "position {pos:.3}s when the tone became audible");
    assert!(
        (vox.duration().as_secs_f64() - 1.0).abs() < 0.05,
        "duration should be the new track's by now"
    );
    thread::sleep(Duration::from_millis(30));
    while let Some(e) = events.try_recv() {
        if let VoxEvent::TrackStarted {
            reason: StartReason::Gapless,
            ..
        } = e
        {
            started_at.get_or_insert_with(Instant::now);
        }
    }
    let started_at = started_at.expect("no TrackStarted(Gapless)");
    let skew = if started_at > heard_at {
        started_at - heard_at
    } else {
        heard_at - started_at
    };
    assert!(skew < Duration::from_millis(60), "event/audio skew {skew:?}");
}

#[test]
fn channel_layout_survives_a_channel_change() {
    // Same input rate, different channel count: a left-only next track must
    // stay left-only (the shared resampler would de-interleave it wrongly).
    let (vox, events, mut tap) = engine();
    if vox.channels() < 2 {
        return;
    }
    let (r, _) = foreign_rates(vox.sample_rate());
    let parts = slices(&[(r, 1, 0.6), (r, 2, 1.5)]);
    let mono = write_slice("layout_mono", parts[0]);
    let left = write_slice("layout_left", parts[1]);
    // Silence the right channel of the stereo slice.
    let mut wav = std::fs::read(&left).unwrap();
    for frame in wav[44..].chunks_exact_mut(4) {
        frame[2..].fill(0);
    }
    std::fs::write(&left, wav).unwrap();

    vox.play(mono.to_str().unwrap()).unwrap();
    vox.set_next(left.to_str().unwrap()).unwrap();
    loop {
        match events.recv_timeout(Duration::from_secs(5)) {
            Some(VoxEvent::TrackStarted {
                reason: StartReason::Gapless,
                ..
            }) => break,
            Some(VoxEvent::DeviceChanged { .. }) => return,
            Some(_) => {}
            None => panic!("no gapless start"),
        }
    }
    thread::sleep(Duration::from_millis(400));
    tap.latest(usize::MAX);
    thread::sleep(Duration::from_millis(40));
    let s = tap.latest(4096).to_vec();
    let ch = vox.channels();
    let rms = |c: usize| {
        let x: Vec<f32> = s.chunks_exact(ch).map(|f| f[c]).collect();
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    };
    let (l, r) = (rms(0), rms(1));
    assert!(l > 0.1, "left should carry the tone, rms {l}");
    assert!(r < l * 0.05, "right should be silent: L {l} R {r}");
}

// ---- Real encoder output ----------------------------------------------------

/// Halves of one continuous tone, each encoded separately (as an album's
/// tracks are), must rejoin without a gap: this exercises each container's
/// delay/padding trimming. Lossy codecs smear the cut a little, so this checks
/// for gaps and dips rather than sample-exact continuity.
fn assert_encoded_halves_rejoin(ext: &str) {
    let dir = "tests/test_suite/gapless";
    let a = format!("{dir}/half_a.{ext}");
    let b = format!("{dir}/half_b.{ext}");
    let (vox, events, mut tap) = engine();
    vox.play(&a).unwrap();
    vox.set_next(&b).unwrap();
    let c = capture(&vox, &events, &mut tap, |_| {});
    if c.rebound {
        return;
    }
    let rate = vox.sample_rate();
    let s = &c.samples;
    let first = s.iter().position(|v| v.abs() > 0.05).unwrap();
    let last = s.iter().rposition(|v| v.abs() > 0.05).unwrap();
    // Total length: both halves, nothing dropped or doubled. (The 30 ms
    // fade-in hides the first ~6 ms below the threshold.)
    let heard = (last - first) as f64 / rate as f64;
    assert!((heard - 2.0).abs() < 0.015, "{ext}: {heard:.4}s of tone (want 2.0)");
    let body = &s[first + rate as usize / 10..last - rate as usize / 50];
    // No gap or dip anywhere, including the seam.
    let period = (rate as f32 / FREQ).ceil() as usize + 1;
    let weakest = body
        .windows(period)
        .step_by(period / 4)
        .map(|w| w.iter().fold(0.0f32, |m, v| m.max(v.abs())))
        .fold(f32::MAX, f32::min);
    assert!(weakest > AMP * 0.8, "{ext}: amplitude dips to {weakest:.3}");
}

#[test]
fn encoded_flac_rejoins() {
    assert_encoded_halves_rejoin("flac");
}

#[test]
fn encoded_mp3_rejoins() {
    assert_encoded_halves_rejoin("mp3");
}

#[test]
fn encoded_aac_rejoins() {
    assert_encoded_halves_rejoin("m4a");
}

#[test]
fn encoded_vorbis_rejoins() {
    assert_encoded_halves_rejoin("ogg");
}

#[cfg(feature = "opus")]
#[test]
fn encoded_opus_rejoins() {
    assert_encoded_halves_rejoin("opus");
}
