//! Wall-clock times as the account's records write them.
//!
//! A moment is microseconds since the Unix epoch, UTC. Parsing follows
//! `datetime.fromisoformat` for the extended forms the records and addons
//! write (`2020-01-01`, `2020-01-01T00:00:00.000+00:00`, any single separator
//! between date and time). A time with no offset is read as UTC: the
//! reference compared such a time with an aware one and raised `TypeError`,
//! a failed request; here it is compared as UTC instead.

pub type Moment = i64;

const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// The way every client writes a time into a record: UTC, milliseconds, Z.
pub fn iso(moment: Moment) -> String {
    let days = moment.div_euclid(MICROS_PER_DAY);
    let within = moment.rem_euclid(MICROS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let seconds = within / MICROS_PER_SECOND;
    let millis = (within % MICROS_PER_SECOND) / 1000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

pub fn now() -> Moment {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_micros() as i64)
}

fn digits(text: &[char], from: usize, count: usize) -> Option<i64> {
    let slice = text.get(from..from + count)?;
    if !slice.iter().all(char::is_ascii_digit) {
        return None;
    }
    slice.iter().collect::<String>().parse().ok()
}

/// `HH[:MM[:SS[.f…]]]` or `HHMM[SS[.f…]]` → (micros into the day, used).
fn parse_time(text: &[char]) -> Option<i64> {
    let hour = digits(text, 0, 2)?;
    let mut at = 2;
    let extended = text.get(2) == Some(&':');
    let mut minute = 0;
    let mut second = 0;
    let mut micros = 0;
    if at < text.len() {
        if extended {
            at += 1;
        }
        minute = digits(text, at, 2)?;
        at += 2;
        if at < text.len() {
            if extended {
                if text[at] != ':' {
                    return None;
                }
                at += 1;
            }
            second = digits(text, at, 2)?;
            at += 2;
            if at < text.len() {
                if !matches!(text[at], '.' | ',') {
                    return None;
                }
                at += 1;
                let fraction = &text[at..];
                if fraction.is_empty() || !fraction.iter().all(char::is_ascii_digit) {
                    return None;
                }
                let taken: String = fraction.iter().take(6).collect();
                let scale = 10i64.pow(6 - taken.len() as u32);
                micros = taken.parse::<i64>().ok()? * scale;
            }
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(((hour * 60 + minute) * 60 + second) * MICROS_PER_SECOND + micros)
}

/// `datetime.fromisoformat(text)` as a UTC moment, `None` where it raises.
pub fn parse_iso(text: &str) -> Option<Moment> {
    let chars: Vec<char> = text.chars().collect();
    let (year, month, day, date_length) = if chars.get(4) == Some(&'-') {
        if chars.get(7) != Some(&'-') {
            return None;
        }
        (
            digits(&chars, 0, 4)?,
            digits(&chars, 5, 2)?,
            digits(&chars, 8, 2)?,
            10,
        )
    } else {
        (
            digits(&chars, 0, 4)?,
            digits(&chars, 4, 2)?,
            digits(&chars, 6, 2)?,
            8,
        )
    };
    if year < 1 || !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let mut moment = days_from_civil(year, month, day) * MICROS_PER_DAY;
    if chars.len() == date_length {
        return Some(moment);
    }
    // One separator of any kind, then the time and an optional offset.
    let rest = &chars[date_length + 1..];
    if rest.is_empty() {
        return None;
    }
    let split = rest.iter().position(|c| matches!(c, '+' | '-' | 'Z'));
    let (time, offset) = match split {
        Some(at) => (&rest[..at], Some(&rest[at..])),
        None => (rest, None),
    };
    moment += parse_time(time)?;
    if let Some(offset) = offset {
        let sign = match offset[0] {
            'Z' if offset.len() == 1 => return Some(moment),
            '+' => 1,
            '-' => -1,
            _ => return None,
        };
        let within = parse_time(&offset[1..])?;
        moment -= sign * within;
    }
    Some(moment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_round_trips_through_the_records_format() {
        let moment = parse_iso("2026-09-26T12:00:00.000+00:00").unwrap();
        assert_eq!(iso(moment), "2026-09-26T12:00:00.000Z");
        assert_eq!(
            iso(parse_iso("2020-02-29").unwrap()),
            "2020-02-29T00:00:00.000Z"
        );
        assert_eq!(
            iso(parse_iso("2020-01-01T03:00:00+03:00").unwrap()),
            "2020-01-01T00:00:00.000Z"
        );
        assert_eq!(
            iso(parse_iso("1969-12-31T23:59:59.9999").unwrap()),
            "1969-12-31T23:59:59.999Z"
        );
    }

    #[test]
    fn what_fromisoformat_refuses_is_none() {
        for text in [
            "",
            "2020",
            "2020-13-01",
            "2019-02-29",
            "2020-01-01T25:00",
            "soon",
            "2020-01-01T",
        ] {
            assert_eq!(parse_iso(text), None, "{text}");
        }
    }
}
