//! Lease deadlines use the existing monotonic clock. [`ResumeWatch`] separately
//! compares uptime with awake time, even where `Instant` includes system sleep.
//! A local scheduling stall advances both counters and is not a suspend.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Shared same-host monotonic epoch in microseconds.
///
/// A missing reading is unknown and must fail closed for input admission; never
/// substitute wall time or a process-local origin. Remote hosts are not comparable.
pub fn host_monotonic_us() -> Option<u64> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryPerformanceCounter(value: *mut i64) -> i32;
            fn QueryPerformanceFrequency(value: *mut i64) -> i32;
        }
        static FREQUENCY: std::sync::LazyLock<Option<u64>> = std::sync::LazyLock::new(|| {
            let mut frequency = 0i64;
            // SAFETY: the API writes one i64 to a valid stack address.
            let ok = unsafe { QueryPerformanceFrequency(&mut frequency) };
            (ok != 0 && frequency > 0).then_some(frequency as u64)
        });
        let frequency = (*FREQUENCY)?;
        let mut ticks = 0i64;
        // SAFETY: the API writes one i64 to a valid stack address.
        if unsafe { QueryPerformanceCounter(&mut ticks) } == 0 || ticks < 0 {
            return None;
        }
        ticks_to_us(ticks as u64, frequency)
    }
    #[cfg(target_os = "linux")]
    {
        linux_us(libc::CLOCK_MONOTONIC)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn linux_us(id: libc::clockid_t) -> Option<u64> {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the OS writes to one valid timespec. Both IDs are system clocks.
    if unsafe { libc::clock_gettime(id, &mut value) } != 0 {
        return None;
    }
    let seconds = u64::try_from(value.tv_sec).ok()?;
    let nanos = u64::try_from(value.tv_nsec).ok()?;
    if nanos >= 1_000_000_000 {
        return None;
    }
    seconds.checked_mul(1_000_000)?.checked_add(nanos / 1_000)
}

#[cfg(any(windows, test))]
fn ticks_to_us(ticks: u64, frequency: u64) -> Option<u64> {
    if frequency == 0 {
        return None;
    }
    u64::try_from(u128::from(ticks) * 1_000_000 / u128::from(frequency)).ok()
}

/// Monotonic and wall-clock milliseconds: the two readings a suspend is visible in.
///
/// The trait is the seam that keeps the decision types pure — the restart circuit and the
/// agent heartbeat are driven by `u64` milliseconds, so a test hands them a
/// [`ManualClock`] and never sleeps.
pub trait Clock {
    /// Monotonic milliseconds since this clock's origin.
    ///
    /// May stop during suspend (Linux) or include it (Windows).
    fn monotonic_ms(&self) -> u64;

    /// Wall-clock milliseconds since the Unix epoch.
    ///
    /// Keeps running across a suspend (`CLOCK_REALTIME`, `SystemTime`).
    fn wall_ms(&self) -> u64;
}

/// The process clock: one `Instant` origin, plus `SystemTime`.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    /// The monotonic origin, shared with the caller's own deadlines.
    origin: Instant,
    host_origin_us: Option<u64>,
}

impl SystemClock {
    /// A clock whose monotonic origin is now.
    pub fn new() -> Self {
        Self::from_origin(Instant::now())
    }

    /// The same, with the monotonic origin given: a loop that already times its
    /// deadlines from one `Instant` keeps them on that scale.
    pub fn from_origin(origin: Instant) -> Self {
        // Sample the host first: rounding/read latency can only shorten a deadline.
        let host_origin_us = host_monotonic_us()
            .and_then(|host| host.checked_sub(origin.elapsed().as_micros().try_into().ok()?));
        Self {
            origin,
            host_origin_us,
        }
    }

    /// The monotonic origin, so deadlines can be built on the same scale.
    pub fn origin(&self) -> Instant {
        self.origin
    }

    /// The fixed same-host issuance anchor for process-relative FSM deadlines.
    pub fn host_origin_us(&self) -> Option<u64> {
        self.host_origin_us
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn monotonic_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn wall_ms(&self) -> u64 {
        // A wall clock set before 1970 is the only way this fails, and it is not worth
        // a panic in a daemon: the reading falls back to the epoch.
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_millis() as u64)
    }
}

/// A clock a test moves by hand.
///
/// [`ManualClock::advance`] is real time passing (both readings move);
/// [`ManualClock::suspend`] is the machine asleep (only wall time moves).
#[derive(Debug, Default, Clone, Copy)]
pub struct ManualClock {
    monotonic_ms: u64,
    wall_ms: u64,
}

impl ManualClock {
    /// A clock at zero on both scales.
    pub fn new() -> Self {
        Self::default()
    }

    /// Real time passes: both readings move by `ms`.
    pub fn advance(&mut self, ms: u64) {
        self.monotonic_ms = self.monotonic_ms.saturating_add(ms);
        self.wall_ms = self.wall_ms.saturating_add(ms);
    }

    /// The machine is suspended for `ms`: wall time moves, the monotonic clock does not.
    pub fn suspend(&mut self, ms: u64) {
        self.wall_ms = self.wall_ms.saturating_add(ms);
    }
}

impl Clock for ManualClock {
    fn monotonic_ms(&self) -> u64 {
        self.monotonic_ms
    }

    fn wall_ms(&self) -> u64 {
        self.wall_ms
    }
}

/// Recognises sleep from the difference between elapsed and awake time.
#[derive(Debug, Clone, Copy)]
pub struct SuspendDetector {
    last_monotonic_ms: u64,
    last_wall_ms: u64,
    threshold_ms: u64,
}

impl SuspendDetector {
    /// A detector whose first sample is `(monotonic_ms, wall_ms)`; a divergence of at
    /// least `threshold_ms` is a suspend.
    pub fn new(monotonic_ms: u64, wall_ms: u64, threshold_ms: u64) -> Self {
        Self {
            last_monotonic_ms: monotonic_ms,
            last_wall_ms: wall_ms,
            threshold_ms,
        }
    }

    /// Reports how late a loop woke relative to its planned monotonic deadline.
    ///
    /// Unlike suspend, scheduler stalls advance both clocks. A peer's silence during
    /// our own stall is not evidence of peer failure; callers re-arm only their silence
    /// watchdog, leaving lease deadlines unchanged.
    pub fn wake_lateness(planned_ms: u64, actual_ms: u64, threshold_ms: u64) -> Option<u64> {
        let late_ms = actual_ms.saturating_sub(planned_ms);
        (late_ms >= threshold_ms).then_some(late_ms)
    }

    /// Returns elapsed time that the first clock did not account for, if
    /// the divergence reaches the threshold. Only differences are compared.
    pub fn observe(&mut self, monotonic_ms: u64, wall_ms: u64) -> Option<u64> {
        let monotonic_delta = monotonic_ms.saturating_sub(self.last_monotonic_ms);
        let wall_delta = wall_ms.saturating_sub(self.last_wall_ms);
        self.last_monotonic_ms = monotonic_ms;
        self.last_wall_ms = wall_ms;
        // A wall clock stepped *backwards* (a correction, not a suspend) saturates to
        // zero here and is never reported as a suspend.
        let unaccounted_ms = wall_delta.saturating_sub(monotonic_delta);
        (unaccounted_ms >= self.threshold_ms).then_some(unaccounted_ms)
    }
}

/// Each process watches independently. In particular, the agent must invalidate
/// its own lease before handling an IPC frame queued on the other side of sleep.
#[derive(Debug)]
pub struct ResumeWatch {
    detector: SuspendDetector,
    fallback: Option<SystemClock>,
}

impl Default for ResumeWatch {
    fn default() -> Self {
        if let Some((awake, elapsed)) = uptime_pair() {
            Self {
                // Allow for differences of one Windows timer tick at either end.
                detector: SuspendDetector::new(awake, elapsed, 64),
                fallback: None,
            }
        } else {
            // Never compare wall time against a sample from the boot clock.
            let clock = SystemClock::new();
            Self {
                detector: SuspendDetector::new(clock.monotonic_ms(), clock.wall_ms(), 2_000),
                fallback: Some(clock),
            }
        }
    }
}

impl ResumeWatch {
    /// Milliseconds asleep, once per observed jump. A missed reading keeps the
    /// last good baseline rather than silently eating the sleep interval.
    pub fn observe(&mut self) -> Option<u64> {
        let (awake, elapsed) = match &self.fallback {
            Some(clock) => (clock.monotonic_ms(), clock.wall_ms()),
            None => uptime_pair()?,
        };
        self.detector.observe(awake, elapsed)
    }
}

// Bracket the measurement so a long preemption between reads cannot itself
// look like sleep. The next valid sample will still see a real difference.
fn bracketed(before: u64, elapsed: u64, after: u64) -> Option<(u64, u64)> {
    (after.checked_sub(before)? <= 16).then_some((after, elapsed))
}

#[cfg(target_os = "linux")]
fn uptime_pair() -> Option<(u64, u64)> {
    bracketed(
        linux_us(libc::CLOCK_MONOTONIC)? / 1_000,
        linux_us(libc::CLOCK_BOOTTIME)? / 1_000,
        linux_us(libc::CLOCK_MONOTONIC)? / 1_000,
    )
}

#[cfg(windows)]
fn uptime_pair() -> Option<(u64, u64)> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTickCount64() -> u64;
        fn QueryUnbiasedInterruptTime(time: *mut u64) -> i32;
    }
    fn awake() -> Option<u64> {
        let mut ticks = 0;
        // SAFETY: the output is a valid u64. Units are 100 ns, not QPC ticks.
        (unsafe { QueryUnbiasedInterruptTime(&mut ticks) } != 0).then_some(ticks / 10_000)
    }
    // SAFETY: the process-independent tick counter takes no pointers.
    bracketed(awake()?, unsafe { GetTickCount64() }, awake()?)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn uptime_pair() -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_read_is_not_a_resume_and_does_not_hide_the_next_sleep() {
        let mut watch = SuspendDetector::new(100, 4_100, 64);
        assert_eq!(bracketed(105, 4_625, 629), None);
        let (a, b) = bracketed(630, 4_630, 632).unwrap();
        assert_eq!(watch.observe(a, b), None);
        let (a, b) = bracketed(650, 54_650, 652).unwrap();
        assert_eq!(watch.observe(a, b), Some(50_000));
        assert_eq!(watch.observe(667, 54_667), None);
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn host_can_compare_awake_and_elapsed_uptime_without_wall_time() {
        let mut watch = ResumeWatch::default();
        assert!(watch.fallback.is_none());
        assert_eq!(watch.observe(), None);
    }

    #[test]
    fn diagnostic_clock_conversion_is_checked_and_not_process_relative() {
        assert_eq!(ticks_to_us(123_456_789, 10_000_000), Some(12_345_678));
        assert_eq!(ticks_to_us(1, 0), None);
        assert_eq!(ticks_to_us(u64::MAX, 1), None);
        assert_eq!(ticks_to_us(u64::MAX, 1_000_000), Some(u64::MAX));
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn diagnostic_host_clock_is_available_and_monotonic_across_threads() {
        let before = host_monotonic_us().expect("native monotonic clock");
        let other = std::thread::spawn(host_monotonic_us)
            .join()
            .expect("reader thread")
            .expect("native monotonic clock");
        let after = host_monotonic_us().expect("native monotonic clock");
        assert!(before <= other && other <= after);
    }

    #[test]
    fn ordinary_time_keeps_both_clocks_together() {
        let mut clock = ManualClock::new();
        let mut detector = SuspendDetector::new(clock.monotonic_ms(), clock.wall_ms(), 2_000);
        clock.advance(50);
        assert_eq!(
            detector.observe(clock.monotonic_ms(), clock.wall_ms()),
            None
        );
        clock.advance(10_000);
        assert_eq!(
            detector.observe(clock.monotonic_ms(), clock.wall_ms()),
            None,
            "ten seconds of real time is not a suspend"
        );
    }

    #[test]
    fn a_suspend_is_the_wall_clock_moving_alone() {
        let mut clock = ManualClock::new();
        let mut detector = SuspendDetector::new(clock.monotonic_ms(), clock.wall_ms(), 2_000);
        clock.advance(50);
        assert_eq!(
            detector.observe(clock.monotonic_ms(), clock.wall_ms()),
            None
        );
        // The laptop slept for two minutes and ten seconds: wall time runs, monotonic
        // time is frozen.
        clock.suspend(130_000);
        assert_eq!(
            detector.observe(clock.monotonic_ms(), clock.wall_ms()),
            Some(130_000)
        );
        // ... and the sample after that is ordinary again.
        clock.advance(50);
        assert_eq!(
            detector.observe(clock.monotonic_ms(), clock.wall_ms()),
            None
        );
    }

    #[test]
    fn a_backwards_step_of_the_wall_clock_is_not_a_suspend() {
        let mut detector = SuspendDetector::new(1_000, 1_000, 2_000);
        assert_eq!(detector.observe(1_050, 500), None);
    }

    #[test]
    fn a_late_loop_wake_is_not_peer_silence() {
        let mut clock = ManualClock::new();
        let mut watchdog = crate::Watchdog::for_core_silence_ms(300, clock.monotonic_ms())
            .expect("valid silence limit");
        let planned = clock.monotonic_ms() + watchdog.heartbeat_ms();
        clock.advance(675);
        let late = SuspendDetector::wake_lateness(planned, clock.monotonic_ms(), 150);
        assert_eq!(late, Some(600));
        assert!(watchdog.silence_exceeded(clock.monotonic_ms()));
        if late.is_some() {
            watchdog.on_frame(clock.monotonic_ms());
        }
        assert!(!watchdog.silence_exceeded(clock.monotonic_ms()));
        // A peer that remains silent while we run on time must still fail.
        for _ in 0..5 {
            let planned = clock.monotonic_ms() + watchdog.heartbeat_ms();
            clock.advance(watchdog.heartbeat_ms());
            assert_eq!(
                SuspendDetector::wake_lateness(planned, clock.monotonic_ms(), 150),
                None
            );
        }
        assert!(watchdog.silence_exceeded(clock.monotonic_ms()));
    }

    #[test]
    fn loop_lateness_uses_the_half_window_boundary_and_ignores_early_wakes() {
        assert_eq!(SuspendDetector::wake_lateness(100, 99, 150), None);
        assert_eq!(SuspendDetector::wake_lateness(100, 249, 150), None);
        assert_eq!(SuspendDetector::wake_lateness(100, 250, 150), Some(150));
    }
}
