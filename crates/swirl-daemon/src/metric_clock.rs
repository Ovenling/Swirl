//! Clock-domain-safe timestamps for presentation latency metrics.

use std::time::Duration;

use rustix::time::{ClockId, clock_gettime};
use thiserror::Error;

const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// A timestamp normalized to nanoseconds in one POSIX clock domain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockTimestamp {
    /// The compositor-advertised POSIX clock identifier.
    pub clock_id: u32,
    /// Nanoseconds elapsed in that clock's domain.
    pub nanoseconds: u64,
}

impl ClockTimestamp {
    /// Builds a timestamp from the fields carried by `wp_presentation`.
    ///
    /// The nanosecond field must be normalized and the combined value must fit
    /// in the metric representation.
    ///
    /// # Errors
    ///
    /// Returns an error when `nanoseconds` is not normalized or the combined
    /// timestamp exceeds `u64` nanoseconds.
    pub fn from_presentation_parts(
        clock_id: u32,
        seconds: u64,
        nanoseconds: u32,
    ) -> Result<Self, MetricClockError> {
        Self::from_parts(clock_id, seconds, u64::from(nanoseconds))
    }

    /// Computes the nonnegative latency from `start` to this timestamp.
    ///
    /// Timestamps from different clock domains are never comparable.
    ///
    /// # Errors
    ///
    /// Returns an error when the clock domains differ or this timestamp
    /// precedes `start`.
    pub fn checked_latency_since(self, start: Self) -> Result<Duration, MetricClockError> {
        if self.clock_id != start.clock_id {
            return Err(MetricClockError::ClockMismatch {
                start_clock_id: start.clock_id,
                end_clock_id: self.clock_id,
            });
        }

        let Some(nanoseconds) = self.nanoseconds.checked_sub(start.nanoseconds) else {
            return Err(MetricClockError::ClockWentBackwards {
                clock_id: self.clock_id,
                start_nanoseconds: start.nanoseconds,
                end_nanoseconds: self.nanoseconds,
            });
        };

        Ok(Duration::from_nanos(nanoseconds))
    }

    fn from_parts(clock_id: u32, seconds: u64, nanoseconds: u64) -> Result<Self, MetricClockError> {
        if nanoseconds >= NANOS_PER_SECOND {
            return Err(MetricClockError::InvalidNanoseconds {
                clock_id,
                nanoseconds,
            });
        }

        let Some(total_nanoseconds) = seconds
            .checked_mul(NANOS_PER_SECOND)
            .and_then(|whole_seconds| whole_seconds.checked_add(nanoseconds))
        else {
            return Err(MetricClockError::TimestampOverflow {
                clock_id,
                seconds,
                nanoseconds,
            });
        };

        Ok(Self {
            clock_id,
            nanoseconds: total_nanoseconds,
        })
    }
}

/// Samples the compositor-advertised POSIX clock through rustix.
///
/// Unsupported or non-representable clock identifiers fail closed instead of
/// silently falling back to a different clock domain.
///
/// # Errors
///
/// Returns an error when rustix cannot represent or sample `clock_id`, or if
/// the clock returns a timestamp outside the metric representation.
pub fn sample_clock(clock_id: u32) -> Result<ClockTimestamp, MetricClockError> {
    let raw_clock_id =
        i32::try_from(clock_id).map_err(|_| MetricClockError::ClockIdOutOfRange(clock_id))?;
    let clock = ClockId::try_from(raw_clock_id)
        .map_err(|_| MetricClockError::UnsupportedClockId(clock_id))?;
    let sample = clock_gettime(clock);
    clock_sample_from_parts(clock_id, sample.tv_sec, sample.tv_nsec)
}

fn clock_sample_from_parts(
    clock_id: u32,
    seconds: i64,
    nanoseconds: i64,
) -> Result<ClockTimestamp, MetricClockError> {
    let seconds = u64::try_from(seconds)
        .map_err(|_| MetricClockError::NegativeClockSeconds { clock_id, seconds })?;
    let nanoseconds =
        u64::try_from(nanoseconds).map_err(|_| MetricClockError::NegativeClockNanoseconds {
            clock_id,
            nanoseconds,
        })?;

    ClockTimestamp::from_parts(clock_id, seconds, nanoseconds)
}

/// Failures that prevent a trustworthy presentation-latency measurement.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum MetricClockError {
    /// The protocol's unsigned identifier cannot be represented as a POSIX
    /// `clockid_t` on Linux.
    #[error("POSIX clock ID {0} is outside the supported integer range")]
    ClockIdOutOfRange(u32),
    /// Rustix does not recognize this identifier as a sampleable POSIX clock.
    #[error("POSIX clock ID {0} is not supported")]
    UnsupportedClockId(u32),
    /// A clock sample contained a negative seconds field.
    #[error("POSIX clock ID {clock_id} returned negative seconds {seconds}")]
    NegativeClockSeconds { clock_id: u32, seconds: i64 },
    /// A clock sample contained a negative nanoseconds field.
    #[error("POSIX clock ID {clock_id} returned negative nanoseconds {nanoseconds}")]
    NegativeClockNanoseconds { clock_id: u32, nanoseconds: i64 },
    /// A raw timestamp's nanoseconds field was not normalized.
    #[error("POSIX clock ID {clock_id} has invalid nanoseconds {nanoseconds}")]
    InvalidNanoseconds { clock_id: u32, nanoseconds: u64 },
    /// A normalized raw timestamp does not fit in a `u64` nanosecond count.
    #[error(
        "POSIX clock ID {clock_id} timestamp {seconds}s {nanoseconds}ns exceeds the metric range"
    )]
    TimestampOverflow {
        clock_id: u32,
        seconds: u64,
        nanoseconds: u64,
    },
    /// Two timestamps use different clock domains.
    #[error("cannot compare POSIX clock ID {start_clock_id} with POSIX clock ID {end_clock_id}")]
    ClockMismatch {
        start_clock_id: u32,
        end_clock_id: u32,
    },
    /// The ending timestamp precedes the starting timestamp.
    #[error(
        "POSIX clock ID {clock_id} moved backwards from {start_nanoseconds}ns to {end_nanoseconds}ns"
    )]
    ClockWentBackwards {
        clock_id: u32,
        start_nanoseconds: u64,
        end_nanoseconds: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLOCK_ID: u32 = 1;

    #[test]
    fn presentation_parts_normalize_to_nanoseconds() {
        let timestamp = ClockTimestamp::from_presentation_parts(CLOCK_ID, 12, 345).unwrap();

        assert_eq!(
            timestamp,
            ClockTimestamp {
                clock_id: CLOCK_ID,
                nanoseconds: 12_000_000_345,
            }
        );
    }

    #[test]
    fn presentation_parts_accept_zero() {
        assert_eq!(
            ClockTimestamp::from_presentation_parts(CLOCK_ID, 0, 0),
            Ok(ClockTimestamp {
                clock_id: CLOCK_ID,
                nanoseconds: 0,
            })
        );
    }

    #[test]
    fn presentation_parts_accept_largest_representable_timestamp() {
        let seconds = u64::MAX / NANOS_PER_SECOND;
        let nanoseconds = u32::try_from(u64::MAX % NANOS_PER_SECOND).unwrap();

        assert_eq!(
            ClockTimestamp::from_presentation_parts(CLOCK_ID, seconds, nanoseconds),
            Ok(ClockTimestamp {
                clock_id: CLOCK_ID,
                nanoseconds: u64::MAX,
            })
        );
    }

    #[test]
    fn presentation_parts_reject_one_billion_nanoseconds() {
        assert_eq!(
            ClockTimestamp::from_presentation_parts(CLOCK_ID, 0, 1_000_000_000),
            Err(MetricClockError::InvalidNanoseconds {
                clock_id: CLOCK_ID,
                nanoseconds: NANOS_PER_SECOND,
            })
        );
    }

    #[test]
    fn presentation_parts_reject_seconds_overflow() {
        let seconds = u64::MAX / NANOS_PER_SECOND + 1;

        assert_eq!(
            ClockTimestamp::from_presentation_parts(CLOCK_ID, seconds, 0),
            Err(MetricClockError::TimestampOverflow {
                clock_id: CLOCK_ID,
                seconds,
                nanoseconds: 0,
            })
        );
    }

    #[test]
    fn presentation_parts_reject_subsecond_overflow() {
        let seconds = u64::MAX / NANOS_PER_SECOND;
        let nanoseconds = u32::try_from(u64::MAX % NANOS_PER_SECOND + 1).unwrap();

        assert_eq!(
            ClockTimestamp::from_presentation_parts(CLOCK_ID, seconds, nanoseconds),
            Err(MetricClockError::TimestampOverflow {
                clock_id: CLOCK_ID,
                seconds,
                nanoseconds: u64::from(nanoseconds),
            })
        );
    }

    #[test]
    fn same_clock_latency_is_checked_and_precise() {
        let start = ClockTimestamp {
            clock_id: CLOCK_ID,
            nanoseconds: 10,
        };
        let end = ClockTimestamp {
            clock_id: CLOCK_ID,
            nanoseconds: 42,
        };

        assert_eq!(
            end.checked_latency_since(start),
            Ok(Duration::from_nanos(32))
        );
    }

    #[test]
    fn zero_latency_is_valid() {
        let timestamp = ClockTimestamp {
            clock_id: CLOCK_ID,
            nanoseconds: 42,
        };

        assert_eq!(
            timestamp.checked_latency_since(timestamp),
            Ok(Duration::ZERO)
        );
    }

    #[test]
    fn different_clock_domains_are_rejected() {
        let start = ClockTimestamp {
            clock_id: 1,
            nanoseconds: 10,
        };
        let end = ClockTimestamp {
            clock_id: 4,
            nanoseconds: 42,
        };

        assert_eq!(
            end.checked_latency_since(start),
            Err(MetricClockError::ClockMismatch {
                start_clock_id: 1,
                end_clock_id: 4,
            })
        );
    }

    #[test]
    fn backwards_clock_is_rejected() {
        let start = ClockTimestamp {
            clock_id: CLOCK_ID,
            nanoseconds: 42,
        };
        let end = ClockTimestamp {
            clock_id: CLOCK_ID,
            nanoseconds: 10,
        };

        assert_eq!(
            end.checked_latency_since(start),
            Err(MetricClockError::ClockWentBackwards {
                clock_id: CLOCK_ID,
                start_nanoseconds: 42,
                end_nanoseconds: 10,
            })
        );
    }

    #[test]
    fn monotonic_clock_can_be_sampled() {
        let clock_id = ClockId::Monotonic as u32;
        let before = sample_clock(clock_id).unwrap();
        let after = sample_clock(clock_id).unwrap();

        assert_eq!(before.clock_id, clock_id);
        assert_eq!(after.clock_id, clock_id);
        assert!(after.checked_latency_since(before).is_ok());
    }

    #[test]
    fn unrepresentable_clock_id_is_rejected() {
        let clock_id = u32::MAX;

        assert_eq!(
            sample_clock(clock_id),
            Err(MetricClockError::ClockIdOutOfRange(clock_id))
        );
    }

    #[test]
    fn unknown_clock_id_is_rejected() {
        let clock_id = i32::MAX as u32;

        assert_eq!(
            sample_clock(clock_id),
            Err(MetricClockError::UnsupportedClockId(clock_id))
        );
    }

    #[test]
    fn clock_sample_parts_reject_negative_seconds() {
        assert_eq!(
            clock_sample_from_parts(CLOCK_ID, -1, 0),
            Err(MetricClockError::NegativeClockSeconds {
                clock_id: CLOCK_ID,
                seconds: -1,
            })
        );
    }

    #[test]
    fn clock_sample_parts_reject_negative_nanoseconds() {
        assert_eq!(
            clock_sample_from_parts(CLOCK_ID, 0, -1),
            Err(MetricClockError::NegativeClockNanoseconds {
                clock_id: CLOCK_ID,
                nanoseconds: -1,
            })
        );
    }

    #[test]
    fn clock_sample_parts_reject_unnormalized_nanoseconds() {
        assert_eq!(
            clock_sample_from_parts(CLOCK_ID, 0, 1_000_000_000),
            Err(MetricClockError::InvalidNanoseconds {
                clock_id: CLOCK_ID,
                nanoseconds: NANOS_PER_SECOND,
            })
        );
    }

    #[test]
    fn clock_sample_parts_reject_total_overflow() {
        assert_eq!(
            clock_sample_from_parts(CLOCK_ID, i64::MAX, 0),
            Err(MetricClockError::TimestampOverflow {
                clock_id: CLOCK_ID,
                seconds: i64::MAX as u64,
                nanoseconds: 0,
            })
        );
    }
}
