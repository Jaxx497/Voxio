use crate::error::VoxError;
use rubato::{Fft, FixedSync, Resampler, audioadapter_buffers::direct::InterleavedSlice};

const RESAMPLER_CHUNK_SIZE: usize = 1024;

/// Wrapper around Rubato's FFT resampler. Returns None when no conversion is needed.
///
/// Delay-compensated: the filter's start-up latency (`output_delay` frames of
/// lead-in) is dropped, and [`flush`](Self::flush) emits the tail still held in
/// the filter. Output frame `n` is input time `n / output_rate` — so a track
/// starts without silence, a seek lands where reported, and a flushed track
/// ends exactly where its audio does.
pub(crate) struct VoxResampler {
    resampler: Fft<f32>,
    output_buf: Vec<f32>,
    input_rate: u32,
    channels: usize,
    /// Lead-in frames still to drop since construction or the last reset.
    skip: usize,
    /// Input frames consumed and output frames emitted since the last reset;
    /// their ratio says exactly how much output the input so far still owes.
    fed: u64,
    emitted: u64,
    /// Flushed since the last reset: the filter is padded with silence.
    flushed: bool,
}

impl VoxResampler {
    pub fn new(
        input_rate: u32,
        output_rate: u32,
        channels: usize,
    ) -> Result<Option<Self>, VoxError> {
        if input_rate == output_rate {
            return Ok(None);
        }

        let resampler = Fft::<f32>::new(
            input_rate as usize,
            output_rate as usize,
            RESAMPLER_CHUNK_SIZE,
            channels,
            FixedSync::Input,
        )
        .map_err(|e| VoxError::Resampler(e.to_string()))?;

        let output_buf = vec![0.0f32; resampler.output_frames_max() * channels];
        let skip = resampler.output_delay();

        Ok(Some(Self {
            resampler,
            output_buf,
            input_rate,
            channels,
            skip,
            fed: 0,
            emitted: 0,
            flushed: false,
        }))
    }

    /// Feed interleaved input. Converted blocks are handed to `output`.
    pub fn process<F>(&mut self, pending: &mut Vec<f32>, mut output: F) -> Result<(), VoxError>
    where
        F: FnMut(&[f32]),
    {
        let frames_needed = self.resampler.input_frames_next();
        let samples_needed = frames_needed * self.channels;

        while pending.len() >= samples_needed {
            let input =
                InterleavedSlice::new(&pending[..samples_needed], self.channels, frames_needed)
                    .map_err(|e| VoxError::Resampler(e.to_string()))?;

            let out_frames_max = self.resampler.output_frames_max();
            let mut out =
                InterleavedSlice::new_mut(&mut self.output_buf, self.channels, out_frames_max)
                    .map_err(|e| VoxError::Resampler(e.to_string()))?;

            let (_, out_frames) = self
                .resampler
                .process_into_buffer(&input, &mut out, None)
                .map_err(|e| VoxError::Resampler(e.to_string()))?;

            pending.drain(..samples_needed);
            self.fed += frames_needed as u64;
            let drop = self.skip.min(out_frames);
            self.skip -= drop;
            if out_frames > drop {
                self.emitted += (out_frames - drop) as u64;
                output(&self.output_buf[drop * self.channels..out_frames * self.channels]);
            }
        }

        Ok(())
    }

    /// End of input: emit everything still owed — the partial `pending` tail and
    /// the audio held in the filter's delay line — and nothing past it. Zero
    /// padding pushes it through; the padding's own output is never emitted.
    /// Leaves the filter dirty: [`reset`](Self::reset) before feeding it again.
    pub fn flush<F>(&mut self, pending: &mut Vec<f32>, mut output: F) -> Result<(), VoxError>
    where
        F: FnMut(&[f32]),
    {
        if self.flushed {
            pending.clear();
            return Ok(()); // the padding fed last time is not audio
        }
        let owed = self.owed_output_frames(pending.len());
        let channels = self.channels;
        let mut emitted = 0usize;
        // A few padded chunks always cover the delay line plus rubato's internal
        // buffering; the bound only guards against a logic slip.
        for _ in 0..8 {
            if emitted >= owed {
                break;
            }
            let samples_needed = self.resampler.input_frames_next() * channels;
            pending.resize(samples_needed.max(pending.len()), 0.0);
            self.process(pending, |block| {
                let take = (block.len() / channels).min(owed - emitted);
                if take > 0 {
                    output(&block[..take * channels]);
                    emitted += take;
                }
            })?;
        }
        pending.clear();
        self.flushed = true;
        Ok(())
    }

    /// Clear internal state after a discontinuity (e.g. a seek).
    pub fn reset(&mut self) {
        self.resampler.reset();
        self.skip = self.resampler.output_delay();
        self.fed = 0;
        self.emitted = 0;
        self.flushed = false;
    }

    pub fn is_flushed(&self) -> bool {
        self.flushed
    }

    pub fn input_rate(&self) -> u32 {
        self.input_rate
    }

    /// Output frames still owed for input already handed over — the unconsumed
    /// `pending` tail plus whatever the filter is holding.
    pub fn owed_output_frames(&self, pending_samples: usize) -> usize {
        if self.flushed {
            return 0;
        }
        let total_in = self.fed + (pending_samples / self.channels) as u64;
        let total_out = (total_in as f64 * self.resampler.resample_ratio()).round() as u64;
        total_out.saturating_sub(self.emitted) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Interleaved input: a small repeating ramp, enough to count frames out.
    fn ramp(frames: usize, channels: usize) -> Vec<f32> {
        (0..frames * channels)
            .map(|i| (i % 100) as f32 * 0.01)
            .collect()
    }

    #[test]
    fn none_when_rates_match() {
        assert!(VoxResampler::new(44100, 44100, 2).unwrap().is_none());
    }

    #[test]
    fn some_when_rates_differ() {
        assert!(VoxResampler::new(44100, 48000, 2).unwrap().is_some());
    }

    #[test]
    fn input_rate_getter() {
        let rs = VoxResampler::new(44100, 48000, 2).unwrap().unwrap();
        assert_eq!(rs.input_rate(), 44100);
    }

    #[test]
    fn upsample_produces_more_frames() {
        let mut rs = VoxResampler::new(44100, 48000, 2).unwrap().unwrap();
        let (channels, in_frames) = (2, 44100); // one second
        let mut pending = ramp(in_frames, channels);

        let mut out_samples = 0usize;
        rs.process(&mut pending, |b| out_samples += b.len())
            .unwrap();

        let out_frames = out_samples / channels;
        let expected = in_frames as f64 * 48000.0 / 44100.0;
        // FFT latency eats a little; stay within a loose band.
        assert!(
            (out_frames as f64) > expected * 0.9 && (out_frames as f64) < expected * 1.1,
            "got {out_frames} frames, expected ~{expected}"
        );
        // Leftover is always less than one input chunk.
        assert!(pending.len() < RESAMPLER_CHUNK_SIZE * channels);
    }

    #[test]
    fn downsample_produces_fewer_frames() {
        let mut rs = VoxResampler::new(48000, 44100, 2).unwrap().unwrap();
        let (channels, in_frames) = (2, 48000);
        let mut pending = ramp(in_frames, channels);

        let mut out_samples = 0usize;
        rs.process(&mut pending, |b| out_samples += b.len())
            .unwrap();

        let out_frames = out_samples / channels;
        let expected = in_frames as f64 * 44100.0 / 48000.0;
        assert!(
            (out_frames as f64) > expected * 0.9 && (out_frames as f64) < expected * 1.1,
            "got {out_frames} frames, expected ~{expected}"
        );
    }

    #[test]
    fn process_leaves_partial_chunk_untouched() {
        let mut rs = VoxResampler::new(44100, 48000, 2).unwrap().unwrap();
        // Fewer samples than one chunk → nothing consumed or emitted.
        let mut pending = ramp(100, 2);
        let mut out_samples = 0usize;
        rs.process(&mut pending, |b| out_samples += b.len())
            .unwrap();
        assert_eq!(out_samples, 0);
        assert_eq!(pending.len(), 100 * 2);
    }

    #[test]
    fn flush_empty_is_noop() {
        let mut rs = VoxResampler::new(44100, 48000, 2).unwrap().unwrap();
        let mut pending = Vec::new();
        let mut out_samples = 0usize;
        rs.flush(&mut pending, |b| out_samples += b.len()).unwrap();
        assert_eq!(out_samples, 0);
    }

    #[test]
    fn mono_channel_upsamples() {
        let mut rs = VoxResampler::new(22050, 44100, 1).unwrap().unwrap();
        let mut pending = ramp(22050, 1);
        let mut out_samples = 0usize;
        rs.process(&mut pending, |b| out_samples += b.len())
            .unwrap();
        assert!(
            out_samples > 22050,
            "2x upsample should roughly double frames"
        );
    }

    /// Resample `secs` of a mono 440 Hz sine fully (process + flush) and return
    /// the output.
    fn resample_sine(rs: &mut VoxResampler, from: u32, secs: f64) -> Vec<f32> {
        let n = (from as f64 * secs) as usize;
        let mut pending: Vec<f32> = (0..n)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / from as f32).sin())
            .collect();
        let mut out = Vec::new();
        rs.process(&mut pending, |b| out.extend_from_slice(b)).unwrap();
        rs.flush(&mut pending, |b| out.extend_from_slice(b)).unwrap();
        out
    }

    #[test]
    fn output_is_time_aligned_and_exact_length() {
        // No lead-in silence and no lost tail: output sample n is the input
        // signal at time n / output_rate, and the length matches the input's.
        for (from, to) in [(44_100, 48_000), (96_000, 48_000), (22_050, 44_100)] {
            let mut rs = VoxResampler::new(from, to, 1).unwrap().unwrap();
            let out = resample_sine(&mut rs, from, 0.5);
            assert_eq!(out.len(), to as usize / 2, "{from}->{to} length");
            // Away from the edges (where the filter sees the signal start/stop).
            let worst = out[200..out.len() - 200]
                .iter()
                .enumerate()
                .map(|(i, &y)| {
                    let t = (i + 200) as f32 / to as f32;
                    (y - (t * 440.0 * std::f32::consts::TAU).sin()).abs()
                })
                .fold(0.0f32, f32::max);
            assert!(worst < 0.01, "{from}->{to}: misaligned by up to {worst}");
        }
    }

    #[test]
    fn reset_restores_alignment() {
        let mut rs = VoxResampler::new(44_100, 48_000, 1).unwrap().unwrap();
        resample_sine(&mut rs, 44_100, 0.1); // leaves the filter dirty
        rs.reset();
        let out = resample_sine(&mut rs, 44_100, 0.5);
        assert_eq!(out.len(), 24_000);
        let y = out[1000];
        let want = (1000.0 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin();
        assert!((y - want).abs() < 0.01, "after reset: {y} vs {want}");
    }

    #[test]
    fn second_flush_emits_nothing() {
        // The zero padding a flush feeds is not audio; flushing again (e.g. a
        // drain flush followed by a format-change handoff) must not emit it.
        let mut rs = VoxResampler::new(44_100, 48_000, 1).unwrap().unwrap();
        let out = resample_sine(&mut rs, 44_100, 0.1);
        assert_eq!(out.len(), 4800);
        let mut again = 0;
        rs.flush(&mut Vec::new(), |b| again += b.len()).unwrap();
        assert_eq!(again, 0);
        assert_eq!(rs.owed_output_frames(0), 0);
    }

    #[test]
    fn owed_plus_emitted_matches_input() {
        let mut rs = VoxResampler::new(44_100, 48_000, 1).unwrap().unwrap();
        assert_eq!(rs.owed_output_frames(441), 480); // fresh: just the pending
        let mut pending = vec![0.5f32; 44_100];
        let mut out = 0;
        rs.process(&mut pending, |b| out += b.len()).unwrap();
        // Whatever the filter is holding, emitted + owed is the full length.
        assert_eq!(out + rs.owed_output_frames(pending.len()), 48_000);
    }

    #[test]
    fn flush_emits_only_real_tail() {
        let mut rs = VoxResampler::new(44100, 48000, 2).unwrap().unwrap();
        let mut pending = ramp(100, 2); // 100 real frames in
        let mut out_frames = 0usize;
        rs.flush(&mut pending, |b| out_frames += b.len() / 2)
            .unwrap();

        let expected = (100.0 * 48000.0 / 44100.0_f64).ceil() as usize; // ≈ 109
        assert_eq!(
            out_frames, expected,
            "must emit real tail, not a padded chunk"
        );
        assert!(pending.is_empty());
    }
}
