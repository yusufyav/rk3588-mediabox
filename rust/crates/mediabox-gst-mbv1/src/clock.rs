//! When a frame is due on the panel, on the clock of the kernel's vblank
//! timestamps.
//!
//! GStreamer presents a buffer when the pipeline clock reads
//!
//! ```text
//!   base_time + running_time(PTS) + latency + ts_offset
//! ```
//!
//! (gstbasesink.c, gst_base_sink_adjust_time: the pipeline's latency added,
//! the sink's ts-offset applied, its render-delay taken off -- so the sink
//! is handed the buffer render-delay early, and that lead is what lets the
//! frame reach the interface before its vblank). The interface schedules on
//! CLOCK_MONOTONIC. The pipeline clock need not be that clock (an audio
//! sink's clock, a network clock), so the due time is carried across by
//! reading both clocks now: due_mono = mono_now + (due_clock - clock_now).
//! When the pipeline clock IS the monotonic system clock the two readings
//! differ by the time between them, well under a microsecond.

/// What GStreamer's own scheduling says about a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub base_time: u64,
    pub running_time: u64,
    pub latency: u64,
    pub ts_offset: i64,
}

impl Timing {
    /// The pipeline-clock time the buffer is to be seen at.
    pub fn due_on_clock(&self) -> Option<u64> {
        self.base_time.checked_add(self.running_time)?.checked_add(self.latency)?.checked_add_signed(self.ts_offset)
    }
}

/// The due time on CLOCK_MONOTONIC, from the clocks read now.
pub fn due_monotonic(timing: Timing, clock_now: u64, mono_now: u64) -> Option<u64> {
    let due = timing.due_on_clock()?;
    let ahead = i128::from(due) - i128::from(clock_now);
    u64::try_from(i128::from(mono_now) + ahead).ok()
}

/// CLOCK_MONOTONIC, ns.
pub fn monotonic_ns() -> u64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid clock id and a timespec on the stack.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn a_frame_is_due_at_base_plus_running_time_plus_latency() {
        let timing = Timing { base_time: 1_000 * MS, running_time: 500 * MS, latency: 34 * MS, ts_offset: 0 };
        assert_eq!(timing.due_on_clock(), Some(1_534 * MS));
        // The pipeline clock is the monotonic clock: nothing moves.
        assert_eq!(due_monotonic(timing, 1_500 * MS, 1_500 * MS), Some(1_534 * MS));
    }

    #[test]
    fn another_pipeline_clock_is_carried_over_by_their_difference() {
        // An audio sink's clock, 7 s behind CLOCK_MONOTONIC.
        let timing = Timing { base_time: 0, running_time: 2_000 * MS, latency: 34 * MS, ts_offset: 0 };
        assert_eq!(due_monotonic(timing, 2_000 * MS, 9_000 * MS), Some(9_034 * MS));
    }

    #[test]
    fn ts_offset_moves_it_either_way() {
        let timing = Timing { base_time: 0, running_time: 100 * MS, latency: 0, ts_offset: -(20 * MS as i64) };
        assert_eq!(timing.due_on_clock(), Some(80 * MS));
        let late = Timing { ts_offset: 20 * MS as i64, ..timing };
        assert_eq!(late.due_on_clock(), Some(120 * MS));
    }

    #[test]
    fn a_due_time_already_past_stays_in_the_past() {
        let timing = Timing { base_time: 0, running_time: 100 * MS, latency: 0, ts_offset: 0 };
        assert_eq!(due_monotonic(timing, 150 * MS, 1_000 * MS), Some(950 * MS));
        assert_eq!(due_monotonic(timing, 150 * MS, 10 * MS), None);
    }

    #[test]
    fn sixty_frames_a_second_are_due_one_period_apart() {
        let period = 1_000_000_000u64 / 60;
        let dues: Vec<u64> = (0..5)
            .map(|n| {
                let timing = Timing { base_time: 10 * MS, running_time: n * period, latency: 34 * MS, ts_offset: 0 };
                due_monotonic(timing, 0, 0).unwrap()
            })
            .collect();
        assert!(dues.windows(2).all(|w| w[1] - w[0] == period));
    }
}
