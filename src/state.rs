use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

#[derive(Default)]
pub(crate) struct SharedState {
    active: AtomicBool, // is a track loaded?
    plays_pending: AtomicU32, // `play` calls the worker has yet to act on
    paused: AtomicBool,
    samples_played: AtomicU64, // playback position, in output samples
    seek_pending: AtomicBool,  // a seek is in progress
    seek_epoch: AtomicU64,     // bumped per seek; pairs with seek_ack
    seek_ack: AtomicU64,       // callback's "I drained the stale audio" signal
    duration_micros: AtomicU64,
    resolved_epoch: AtomicU64, // track whose estimated duration a scan has settled
    track_epoch: AtomicU64, // bumped per track; invalidates stale duration scans
    callback_count: AtomicU64, // heartbeat — the watchdog reads this
    rebuilding: AtomicBool, // stream is being rebuilt
    rebuild_gen: AtomicU64, // bumped per completed (re)build; watchdog re-baselines on change
    shutdown: AtomicBool,
    output_rate: AtomicU32,
    output_channels: AtomicUsize,
    volume: AtomicU32, // perceptual volume as f32 bits; init'd to 1.0 by the engine
    /// Gapless boundary as a ring read index + 1 (0 = none). The callback zeroes
    /// position when its reads pass it — i.e. when the next track becomes audible.
    handoff_at: AtomicU64,
    /// The next track's duration, published together with the position reset.
    handoff_duration_micros: AtomicU64,
}

/// Perceptual → linear-gain taper. A raw multiply is linear gain, which sounds
/// abrupt at low fader positions; a square law approximates the ear's response,
/// so equal slider steps feel like equal loudness steps. Unity (1.0) maps to
/// unity gain; the 1.5 max maps to 2.25 linear (+7 dB), which clips hot material
/// — the output callback soft-clips those peaks.
fn volume_to_gain(v: f32) -> f32 {
    v * v
}

impl SharedState {
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Playing, or about to: covers a `play` still in the queue, which `active`
    /// can't — a stop or track end ahead of it would clear the flag.
    pub(crate) fn is_engaged(&self) -> bool {
        // Pending first: the worker sets `active` before it settles a play.
        self.plays_pending.load(Ordering::Acquire) > 0 || self.is_active()
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Returns number of samples played so far
    pub(crate) fn get_samples(&self) -> u64 {
        self.samples_played.load(Ordering::Acquire)
    }

    pub(crate) fn is_seeking(&self) -> bool {
        self.seek_pending.load(Ordering::Acquire)
    }

    /// Returns the playable duration in seconds
    pub(crate) fn get_duration_secs(&self) -> f64 {
        self.duration_micros.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    /// Live output sample rate; updated by the supervisor on rebuild
    pub(crate) fn output_rate(&self) -> u32 {
        self.output_rate.load(Ordering::Acquire)
    }

    /// Live output channel count; updated by the supervisor on rebuild
    pub(crate) fn output_channels(&self) -> usize {
        self.output_channels.load(Ordering::Acquire)
    }

    // ======================
    //      Write State
    // =====================

    /// Set status of player activity
    ///
    /// `true`   => Something is loaded
    /// `false`  => Player is empty
    pub(crate) fn set_active(&self, val: bool) {
        self.active.store(val, Ordering::Release);
    }

    /// A `play` was queued; balanced by [`settle_plays`](Self::settle_plays).
    pub(crate) fn queue_play(&self) {
        self.plays_pending.fetch_add(1, Ordering::AcqRel);
    }

    /// `n` queued plays have been acted on, superseded, or never sent.
    pub(crate) fn settle_plays(&self, n: u32) {
        self.plays_pending.fetch_sub(n, Ordering::AcqRel);
    }

    /// Set paused status of player. Only the decoder worker writes this.
    pub(crate) fn set_paused(&self, val: bool) {
        self.paused.store(val, Ordering::Relaxed);
    }

    pub(crate) fn set_samples(&self, samples: u64) {
        self.samples_played.store(samples, Ordering::SeqCst);
    }

    /// Add samples to existing value
    pub(crate) fn add_samples(&self, val: u64) {
        self.samples_played.fetch_add(val, Ordering::Release);
    }

    /// Clear all samples
    pub(crate) fn reset_samples(&self) {
        self.samples_played.store(0, Ordering::Release);
    }

    /// Set the playable duration in seconds
    pub(crate) fn set_duration_secs(&self, secs: f64) {
        let micros = (secs * 1_000_000.0) as u64;
        self.duration_micros.store(micros, Ordering::Release);
    }

    /// Mark a new track as current, returning its epoch. A duration scan applies
    /// its result only while the epoch still matches, so a track change or stop
    /// discards an in-flight scan.
    pub(crate) fn bump_track_epoch(&self) -> u64 {
        self.track_epoch.fetch_add(1, Ordering::Release) + 1
    }

    /// Current track epoch.
    pub(crate) fn track_epoch(&self) -> u64 {
        self.track_epoch.load(Ordering::Acquire)
    }

    /// A scan has settled the duration of track `epoch`.
    pub(crate) fn set_duration_resolved(&self, epoch: u64) {
        self.resolved_epoch.store(epoch, Ordering::Release);
    }

    /// Has a scan settled the current track's duration?
    pub(crate) fn duration_resolved(&self) -> bool {
        self.resolved_epoch.load(Ordering::Acquire) == self.track_epoch()
    }

    /// Record the live output format; called by the supervisor on (re)build
    pub(crate) fn set_output_format(&self, rate: u32, channels: usize) {
        self.output_rate.store(rate, Ordering::Release);
        self.output_channels.store(channels, Ordering::Release);
    }

    // ======================
    //      Volume
    // ======================

    /// Current volume on the caller-facing perceptual scale (`0.0..=1.5`), i.e.
    /// the last value passed to [`set_volume`](Self::set_volume).
    pub(crate) fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    /// Set the perceptual volume, clamped to `0.0..=1.5`. Read live by the audio
    /// callback, so it takes effect immediately (even while paused). NaN is
    /// ignored: it would stick in the callback's smoothed gain for good.
    pub(crate) fn set_volume(&self, v: f32) {
        if v.is_nan() {
            return;
        }
        let clamped = v.clamp(0.0, 1.5);
        self.volume.store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Current volume as a linear gain multiplier for the audio callback — the
    /// perceptual value run through the loudness taper.
    pub(crate) fn volume_gain(&self) -> f32 {
        volume_to_gain(self.volume())
    }

    // ======================
    //      Seek Control
    // ======================

    /// Signal that a seek operation has started.
    ///
    /// The epoch is bumped before the pending flag so a callback that observes
    /// the flag (Acquire) also sees the new epoch.
    pub(crate) fn start_seek(&self) {
        self.seek_epoch.fetch_add(1, Ordering::Relaxed);
        self.seek_pending.store(true, Ordering::Release);
    }

    /// Signal that a seek operation has completed.
    pub(crate) fn finish_seek(&self) {
        self.seek_pending.store(false, Ordering::Release);
    }

    /// Current seek epoch; bumped on every `start_seek`
    pub(crate) fn seek_epoch(&self) -> u64 {
        self.seek_epoch.load(Ordering::Relaxed)
    }

    /// Audio callback's acknowledgement that it drained the ring for `epoch`
    pub(crate) fn ack_seek(&self, epoch: u64) {
        self.seek_ack.store(epoch, Ordering::Release);
    }

    /// Has the audio callback drained the ring for the current epoch?
    pub(crate) fn seek_acked(&self) -> bool {
        self.seek_ack.load(Ordering::Acquire) == self.seek_epoch()
    }

    // ======================
    //      Gapless Handoff
    // ======================

    /// Arm a gapless boundary at ring read index `at` (samples ever read from
    /// the current ring, drains included), where the duration becomes `secs`.
    pub(crate) fn set_handoff(&self, at: u64, secs: f64) {
        self.handoff_duration_micros
            .store((secs * 1_000_000.0) as u64, Ordering::Relaxed);
        self.handoff_at.store(at + 1, Ordering::Release);
    }

    pub(crate) fn clear_handoff(&self) {
        self.handoff_at.store(0, Ordering::Release);
    }

    /// Is a boundary armed that the callback has not yet played past?
    pub(crate) fn handoff_pending(&self) -> bool {
        self.handoff_at.load(Ordering::Acquire) != 0
    }

    /// Callback side: once `read` (the ring read index after this callback)
    /// reaches the armed boundary, disarm it, switch to the next track's
    /// duration, and return how many samples of it have already been read.
    pub(crate) fn cross_handoff(&self, read: u64) -> Option<u64> {
        let armed = self.handoff_at.load(Ordering::Acquire);
        if armed == 0 || read < armed - 1 {
            return None;
        }
        self.handoff_at
            .compare_exchange(armed, 0, Ordering::AcqRel, Ordering::Relaxed)
            .ok()
            .map(|_| {
                let micros = self.handoff_duration_micros.load(Ordering::Relaxed);
                self.duration_micros.store(micros, Ordering::Release);
                read - (armed - 1)
            })
    }

    // ==========================
    //      Stream Liveness
    // ==========================

    /// Incremented by the audio callback on every invocation
    pub(crate) fn bump_callback(&self) {
        self.callback_count.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn callback_count(&self) -> u64 {
        self.callback_count.load(Ordering::Relaxed)
    }

    /// Gates the decoder and audio callback while the stream is rebuilt
    pub(crate) fn set_rebuilding(&self, val: bool) {
        self.rebuilding.store(val, Ordering::Release);
    }

    pub(crate) fn is_rebuilding(&self) -> bool {
        self.rebuilding.load(Ordering::Acquire)
    }

    /// Bumped per completed (re)build. Lets the watchdog re-baseline after a rebuild
    /// it missed in flight, instead of re-detecting the new device as a default change.
    pub(crate) fn bump_rebuild_generation(&self) {
        self.rebuild_gen.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn rebuild_generation(&self) -> u64 {
        self.rebuild_gen.load(Ordering::Acquire)
    }

    /// Engine teardown flag; unblocks busy loops so threads can join
    pub(crate) fn set_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_unstarted_is_acked() {
        assert!(SharedState::default().seek_acked()); // epoch 0 == ack 0
    }

    #[test]
    fn start_seek_bumps_epoch_and_unacks() {
        let s = SharedState::default();
        let before = s.seek_epoch();
        s.start_seek();
        assert_eq!(s.seek_epoch(), before + 1);
        assert!(s.is_seeking());
        assert!(!s.seek_acked());
    }

    #[test]
    fn ack_must_match_current_epoch() {
        let s = SharedState::default();
        s.start_seek();
        let epoch = s.seek_epoch();
        s.ack_seek(epoch - 1); // stale ack from a prior seek
        assert!(!s.seek_acked());
        s.ack_seek(epoch);
        assert!(s.seek_acked());
    }

    #[test]
    fn restarted_seek_invalidates_prior_ack() {
        // A new seek before the callback acks must re-arm the drain wait, or
        // wait_for_seek_drain would skip draining stale audio.
        let s = SharedState::default();
        s.start_seek();
        s.ack_seek(s.seek_epoch());
        assert!(s.seek_acked());
        s.start_seek();
        assert!(!s.seek_acked());
    }

    #[test]
    fn finish_seek_clears_pending() {
        let s = SharedState::default();
        s.start_seek();
        s.finish_seek();
        assert!(!s.is_seeking());
    }

    #[test]
    fn volume_clamps_and_tapers() {
        let s = SharedState::default();
        s.set_volume(1.0);
        assert_eq!(s.volume(), 1.0);
        assert_eq!(s.volume_gain(), 1.0); // unity maps to unity gain

        s.set_volume(-0.5); // below range
        assert_eq!(s.volume(), 0.0);
        assert_eq!(s.volume_gain(), 0.0);

        s.set_volume(5.0); // above range
        assert_eq!(s.volume(), 1.5);
        assert!((s.volume_gain() - 2.25).abs() < 1e-6); // max maps to +7 dB

        s.set_volume(f32::NAN); // ignored
        assert_eq!(s.volume(), 1.5);

        s.set_volume(0.5);
        assert!((s.volume_gain() - 0.25).abs() < 1e-6); // square-law taper
    }

    #[test]
    fn handoff_crosses_once_at_boundary() {
        let s = SharedState::default();
        assert_eq!(s.cross_handoff(100), None); // nothing armed
        s.set_handoff(500, 3.0);
        assert!(s.handoff_pending());
        assert_eq!(s.cross_handoff(499), None); // old track still playing
        assert_eq!(s.cross_handoff(520), Some(20)); // 20 samples into the next
        assert_eq!(s.get_duration_secs(), 3.0); // duration switches with it
        assert!(!s.handoff_pending());
        assert_eq!(s.cross_handoff(600), None); // disarmed
        s.set_handoff(0, 1.0);
        assert_eq!(s.cross_handoff(0), Some(0)); // boundary at the read point
    }

    #[test]
    fn queued_play_survives_a_stop() {
        let s = SharedState::default();
        s.queue_play();
        s.set_active(false); // the stop ahead of it
        assert!(s.is_engaged() && !s.is_active());
        s.set_active(true);
        s.settle_plays(1);
        assert!(s.is_engaged());
        s.set_active(false);
        assert!(!s.is_engaged());
    }

    #[test]
    fn samples_set_add_reset() {
        let s = SharedState::default();
        s.set_samples(100);
        assert_eq!(s.get_samples(), 100);
        s.add_samples(50);
        assert_eq!(s.get_samples(), 150);
        s.reset_samples();
        assert_eq!(s.get_samples(), 0);
    }
}
