//! Clicks and pops: every way playback starts, stops, or jumps must ramp rather
//! than cut, and loud material must round off rather than hard-clip.
//!
//! Each test captures the device-bound output (the tap records every callback,
//! silence included) and looks for a sample-to-sample step a 440 Hz tone can't
//! make on its own — the signature of a cut mid-waveform.
//!
//! Run with `--test-threads=1`: every test opens the real output device.

use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use voxio::{TapHandle, Vox, VoxEvent, VoxEvents};

const FREQ: f32 = 440.0;

/// Something to do to the engine `.0` seconds into a capture.
type Action = (f64, Box<dyn Fn(&Vox)>);
const AMP: f32 = 0.5;

/// A 16-bit stereo WAV at 44.1 kHz; `sample(t)` gives the value at `t` seconds.
fn write_wav(tag: &str, secs: f64, sample: impl Fn(f64) -> f32) -> PathBuf {
    let rate = 44_100u32;
    let frames = (rate as f64 * secs) as usize;
    let data_len = (frames * 4) as u32;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    for v in [16u32.to_le_bytes(), [1, 0, 2, 0], rate.to_le_bytes(), (rate * 4).to_le_bytes()] {
        b.extend_from_slice(&v);
    }
    b.extend_from_slice(&[4, 0, 16, 0]);
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for f in 0..frames {
        let v = (sample(f as f64 / rate as f64).clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        b.extend_from_slice(&v.to_le_bytes());
        b.extend_from_slice(&v.to_le_bytes());
    }
    let path = std::env::temp_dir().join(format!("voxio_pops_{tag}.wav"));
    std::fs::write(&path, b).unwrap();
    path
}

fn tone(tag: &str, secs: f64) -> String {
    let path = write_wav(tag, secs, |t| {
        AMP * (t * FREQ as f64 * std::f64::consts::TAU).sin() as f32
    });
    path.to_str().unwrap().to_string()
}

/// Engine with start-up settled (some backends rebind fresh engines once).
fn engine() -> (Vox, VoxEvents, TapHandle) {
    let (mut vox, events) = Vox::new().expect("engine");
    let tap = vox.take_tap().unwrap();
    thread::sleep(Duration::from_millis(300));
    while events.try_recv().is_some() {}
    (vox, events, tap)
}

/// Capture the first output channel for `secs`, running each action once its
/// time comes. `None` if the device was rebuilt mid-capture (a rebuild is a
/// cut by nature, so the run proves nothing).
fn capture(
    vox: &Vox,
    events: &VoxEvents,
    tap: &mut TapHandle,
    secs: f64,
    mut actions: Vec<Action>,
) -> Option<Vec<f32>> {
    let ch = vox.channels();
    let mut out = vec![];
    tap.latest(usize::MAX);
    let start = Instant::now();
    while start.elapsed().as_secs_f64() < secs {
        let now = start.elapsed().as_secs_f64();
        actions.retain(|(at, act)| {
            let due = *at <= now;
            if due {
                act(vox);
            }
            !due
        });
        while let Some(e) = events.try_recv() {
            if matches!(e, VoxEvent::DeviceChanged { .. }) {
                return None;
            }
        }
        out.extend(tap.latest(usize::MAX).chunks_exact(ch).map(|f| f[0]));
        thread::sleep(Duration::from_millis(1));
    }
    Some(out)
}

/// No step bigger than the tone itself can make (plus fade slope and slack).
fn assert_no_click(name: &str, s: &[f32], rate: u32) {
    let limit = AMP * std::f32::consts::TAU * FREQ / rate as f32 * 1.2 + 0.01;
    let (at, worst) = s
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .enumerate()
        .fold((0, 0.0f32), |m, (i, d)| if d > m.1 { (i, d) } else { m });
    assert!(
        worst <= limit,
        "{name}: click — step {worst:.4} at {:.3}s (limit {limit:.4})",
        at as f64 / rate as f64
    );
}

fn run(name: &str, secs: f64, setup: impl Fn(&Vox), actions: Vec<Action>) {
    let (vox, events, mut tap) = engine();
    setup(&vox);
    thread::sleep(Duration::from_millis(250)); // clear of the start fade-in
    let Some(s) = capture(&vox, &events, &mut tap, secs, actions) else {
        eprintln!("{name}: skipped, the device was rebuilt mid-test");
        return;
    };
    assert!(s.iter().any(|v| v.abs() > AMP * 0.9), "{name}: no audio captured");
    assert_no_click(name, &s, vox.sample_rate());
}

#[test]
fn pause_and_resume_ramp() {
    let t = tone("pause", 4.0);
    run(
        "pause/resume",
        1.2,
        |v| v.play(&t).unwrap(),
        vec![
            (0.3, Box::new(|v: &Vox| v.pause())),
            (0.7, Box::new(|v: &Vox| v.resume())),
        ],
    );
}

#[test]
fn resume_mid_fade_out_reverses_smoothly() {
    // Resume lands while the pause's fade-out is still playing: the fade must
    // turn around from where it is, not restart from silence.
    let t = tone("pause_flip", 4.0);
    run(
        "pause/resume flip",
        1.2,
        |v| v.play(&t).unwrap(),
        // Several gaps, so some flips land mid-fade whatever the callback
        // period. Under ~20 ms the worker batches pause+resume into a no-op.
        [22, 26, 30, 34, 38]
            .iter()
            .enumerate()
            .flat_map(|(i, gap)| {
                let at = 0.2 + i as f64 * 0.2;
                [
                    (at, Box::new(|v: &Vox| v.pause()) as Box<dyn Fn(&Vox)>),
                    (at + *gap as f64 / 1000.0, Box::new(|v: &Vox| v.resume())),
                ]
            })
            .collect(),
    );
}

#[test]
fn seek_ramps_out_and_in() {
    let t = tone("seek", 6.0);
    run(
        "seek",
        1.0,
        |v| v.play(&t).unwrap(),
        // An odd offset so the new position starts mid-waveform.
        vec![
            (0.3, Box::new(|v: &Vox| v.seek_to(3.1234))),
            (0.6, Box::new(|v: &Vox| v.seek_relative(-1.0057))),
        ],
    );
}

#[test]
fn skipping_to_another_track_ramps() {
    let a = tone("skip_a", 4.0);
    let b = write_wav("skip_b", 4.0, |t| {
        // Starts at the tone's peak: the hardest case for a cold start.
        AMP * (t * FREQ as f64 * std::f64::consts::TAU + std::f64::consts::FRAC_PI_2).cos() as f32
    });
    let b = b.to_str().unwrap().to_string();
    run(
        "skip",
        0.8,
        |v| v.play(&a).unwrap(),
        vec![(0.3, Box::new(move |v: &Vox| v.play(&b).unwrap()))],
    );
}

#[test]
fn stop_ramps_out() {
    let t = tone("stop", 4.0);
    run(
        "stop",
        0.7,
        |v| v.play(&t).unwrap(),
        vec![(0.3, Box::new(|v: &Vox| v.stop()))],
    );
}

#[test]
fn paused_seek_then_resume_ramps() {
    // Scrubbing while paused: the new position must still fade in on resume.
    let t = tone("pause_seek", 6.0);
    run(
        "paused seek",
        1.2,
        |v| v.play(&t).unwrap(),
        vec![
            (0.2, Box::new(|v: &Vox| v.pause())),
            (0.4, Box::new(|v: &Vox| v.seek_to(2.7771))),
            (0.7, Box::new(|v: &Vox| v.resume())),
        ],
    );
}

#[test]
fn hot_master_is_soft_clipped_not_flattened() {
    // A clipped-at-full-scale master: square-ish, so resampling it overshoots
    // past 1.0 between samples. The output must round those peaks off — never
    // pin them flat at full scale the way a hard clip does.
    let path = write_wav("hot", 3.0, |t| {
        (1.5 * (t * FREQ as f64 * std::f64::consts::TAU).sin() as f32).clamp(-1.0, 1.0)
    });
    let (vox, events, mut tap) = engine();
    vox.play(path.to_str().unwrap()).unwrap();
    thread::sleep(Duration::from_millis(250));
    let Some(s) = capture(&vox, &events, &mut tap, 1.0, vec![]) else {
        return;
    };
    let peak = s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(peak > 0.95, "hot signal should reach the soft-clip range: {peak}");
    assert!(peak < 1.0, "peaks must stay below full scale: {peak}");
    // A hard clip shows as runs of identical samples pinned at the ceiling.
    let pinned = s
        .windows(3)
        .filter(|w| w[0].abs() > 0.99 && w[0] == w[1] && w[1] == w[2])
        .count();
    assert_eq!(pinned, 0, "{pinned} flat-topped runs at full scale");
}
