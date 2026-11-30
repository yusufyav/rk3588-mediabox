//! Our own count of the day's YouTube Data API quota, so the application
//! stops asking before YouTube refuses and can say why.
//!
//! Since 2026-06-01 `search.list` is charged to its own bucket (100 calls a
//! day by default); everything else to the 10,000-unit bucket. Both reset at
//! midnight Pacific Time.
//! https://developers.google.com/youtube/v3/determine_quota_cost

use std::collections::HashMap;

use crate::error::{Bucket, Error};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Call {
    Search,
    List,
    /// videos.rate, subscriptions.insert/delete, commentThreads.insert,
    /// playlistItems.insert/delete.
    Write,
}

impl Call {
    pub fn bucket(self) -> Bucket {
        match self {
            Self::Search => Bucket::Search,
            _ => Bucket::Units,
        }
    }

    pub fn cost(self) -> u32 {
        match self {
            Self::Search | Self::List => 1,
            Self::Write => 50,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub search_calls: u32,
    pub units: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            search_calls: 100,
            units: 10_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Ledger {
    limits: Limits,
    /// The Pacific-Time day the counts belong to (days since 1970-01-01).
    day: i64,
    used: HashMap<Bucket, u32>,
}

impl Ledger {
    pub fn new(limits: Limits) -> Self {
        Ledger {
            limits,
            day: i64::MIN,
            used: HashMap::new(),
        }
    }

    fn limit(&self, bucket: Bucket) -> u32 {
        match bucket {
            Bucket::Search => self.limits.search_calls,
            Bucket::Units => self.limits.units,
        }
    }

    fn roll(&mut self, unix: i64) {
        let day = pacific_day(unix);
        if day != self.day {
            self.day = day;
            self.used.clear();
        }
    }

    /// Book a call before it is sent; refused when it would pass the day's
    /// limit. A refused call is not charged.
    pub fn charge(&mut self, call: Call, unix: i64) -> Result<(), Error> {
        self.roll(unix);
        let bucket = call.bucket();
        let used = self.used.entry(bucket).or_insert(0);
        if *used + call.cost()
            > match bucket {
                Bucket::Search => self.limits.search_calls,
                Bucket::Units => self.limits.units,
            }
        {
            return Err(Error::Quota(bucket));
        }
        *used += call.cost();
        Ok(())
    }

    /// YouTube said the bucket is spent whatever we counted: believe it for
    /// the rest of the day.
    pub fn exhaust(&mut self, bucket: Bucket, unix: i64) {
        self.roll(unix);
        let limit = self.limit(bucket);
        self.used.insert(bucket, limit);
    }

    pub fn left(&mut self, bucket: Bucket, unix: i64) -> u32 {
        self.roll(unix);
        self.limit(bucket)
            .saturating_sub(*self.used.get(&bucket).unwrap_or(&0))
    }
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The nth Sunday of a month, as days since the epoch.
fn nth_sunday(y: i64, m: u32, n: i64) -> i64 {
    let first = days_from_civil(y, m, 1);
    let weekday = (first + 4).rem_euclid(7); // 1970-01-01 was a Thursday (4)
    first + (7 - weekday).rem_euclid(7) + 7 * (n - 1)
}

/// The day in America/Los_Angeles: UTC−8, UTC−7 from the second Sunday of
/// March 02:00 to the first Sunday of November 02:00 (US rules since 2007).
pub fn pacific_day(unix: i64) -> i64 {
    let (y, _, _) = civil(unix.div_euclid(86_400));
    let dst_on = nth_sunday(y, 3, 2) * 86_400 + 10 * 3600; // 02:00 PST
    let dst_off = nth_sunday(y, 11, 1) * 86_400 + 9 * 3600; // 02:00 PDT
    let offset = if (dst_on..dst_off).contains(&unix) {
        7
    } else {
        8
    };
    (unix - offset * 3600).div_euclid(86_400)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_day_turns_at_midnight_in_los_angeles() {
        // 2026-11-30 07:59:59Z = 23:59:59 PST on the 29th; a second later the 30th.
        let before = 1_796_025_599;
        assert_eq!(civil(pacific_day(before)), (2026, 11, 29));
        assert_eq!(civil(pacific_day(before + 1)), (2026, 11, 30));
        // Summer: 2026-07-01 06:59:59Z = 23:59:59 PDT on 30 June.
        let summer = days_from_civil(2026, 7, 1) * 86_400 + 6 * 3600 + 3599;
        assert_eq!(civil(pacific_day(summer)), (2026, 6, 30));
        assert_eq!(civil(pacific_day(summer + 1)), (2026, 7, 1));
    }

    #[test]
    fn daylight_time_starts_and_ends_on_the_right_sundays() {
        assert_eq!(civil(nth_sunday(2026, 3, 2)), (2026, 3, 8));
        assert_eq!(civil(nth_sunday(2026, 11, 1)), (2026, 11, 1));
        assert_eq!(civil(nth_sunday(2027, 3, 2)), (2027, 3, 14));
    }

    #[test]
    fn searches_have_their_own_hundred_and_writes_cost_fifty() {
        let now = 1_796_000_000;
        let mut l = Ledger::new(Limits::default());
        for _ in 0..100 {
            l.charge(Call::Search, now).unwrap();
        }
        assert_eq!(
            l.charge(Call::Search, now),
            Err(Error::Quota(Bucket::Search))
        );
        // The unit bucket is untouched by searches.
        assert_eq!(l.left(Bucket::Units, now), 10_000);
        l.charge(Call::Write, now).unwrap();
        assert_eq!(l.left(Bucket::Units, now), 9_950);
        // Next Pacific day: all back.
        assert_eq!(l.left(Bucket::Search, now + 86_400), 100);
    }

    #[test]
    fn a_refusal_from_youtube_holds_for_the_rest_of_the_day() {
        let now = 1_796_000_000;
        let mut l = Ledger::new(Limits::default());
        l.exhaust(Bucket::Units, now);
        assert_eq!(l.charge(Call::List, now), Err(Error::Quota(Bucket::Units)));
        assert!(l.charge(Call::Search, now).is_ok());
    }
}
