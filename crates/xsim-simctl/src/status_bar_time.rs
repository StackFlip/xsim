//! The values that `status_bar override --time` takes, as measured on a Mac.

use std::process::Command;

const MINUTES_PER_DAY: u64 = 24 * 60;

/// The time that the status bar shows for `value`, such as `9:41`. `None` for a value that Apple refuses.
///
/// `local` returns the hours and minutes of the user's clock at a Unix time.
pub(crate) fn shown(value: &str, local: impl Fn(i64) -> Option<(u64, u64)>) -> Option<String> {
    let minutes = if let Some(minutes) = clock_minutes(value) {
        minutes
    } else {
        let (hours, minutes) = local(unix_time(value)?)?;
        hours.checked_mul(60)?.checked_add(minutes)?
    };
    let minutes = minutes % MINUTES_PER_DAY;
    let hour = match minutes / 60 % 12 {
        0 => 12,
        hour => hour,
    };
    Some(format!("{hour}:{:02}", minutes % 60))
}

/// `hours:minutes`, which run over (`9:60` is 10:00). Apple refuses a zero, and with it every full hour.
fn clock_minutes(value: &str) -> Option<u64> {
    let (hours, minutes) = value.split_once(':')?;
    let number = |text: &str| text.parse::<u64>().ok().filter(|number| *number > 0);
    number(hours)?
        .checked_mul(60)?
        .checked_add(number(minutes)?)
}

/// The Unix time of `2007-01-09T09:41:00.000Z`. Apple needs the milliseconds, and `Z` or `+02:00`.
fn unix_time(value: &str) -> Option<i64> {
    let (moment, zone) = value.split_at_checked(23)?;
    let shape: String = moment
        .chars()
        .map(|c| if c.is_ascii_digit() { '0' } else { c })
        .collect();
    if shape != "0000-00-00T00:00:00.000" {
        return None;
    }
    let number = |from: usize, to: usize| moment.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let is_real = (1..=days_in(year, month)?).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..60).contains(&second);
    if !is_real {
        return None;
    }
    let seconds = (days_since_1970(year, month, day) * 24 + hour) * 3600 + minute * 60 + second;
    Some(seconds - zone_seconds(zone)?)
}

fn zone_seconds(zone: &str) -> Option<i64> {
    if zone == "Z" {
        return Some(0);
    }
    let (sign, rest) = match zone.split_at_checked(1)? {
        ("+", rest) => (1, rest),
        ("-", rest) => (-1, rest),
        _ => return None,
    };
    let (hours, minutes) = rest.split_once(':')?;
    let number = |text: &str, end: i64| {
        let is_plain = text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_digit());
        let number = text.parse::<i64>().ok().filter(|_| is_plain)?;
        (number < end).then_some(number)
    };
    Some(sign * (number(hours, 24)? * 3600 + number(minutes, 60)? * 60))
}

fn days_in(year: i64, month: i64) -> Option<i64> {
    let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        2 => Some(if is_leap { 29 } else { 28 }),
        4 | 6 | 9 | 11 => Some(30),
        1..=12 => Some(31),
        _ => None,
    }
}

/// Days of the Gregorian calendar, counted in years that begin in March so that a leap day comes last.
fn days_since_1970(year: i64, month: i64, day: i64) -> i64 {
    let year = if month > 2 { year } else { year - 1 };
    let months_since_march = (month + 9) % 12;
    let leap_days = year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    365 * year + leap_days + (153 * months_since_march + 2) / 5 + day - 1 - 719_468
}

/// Hours and minutes of this computer's clock at a Unix time, in the zone of the user.
pub(crate) fn local_clock(unix_time: i64) -> Option<(u64, u64)> {
    let output = Command::new("date")
        .arg(format!("--date=@{unix_time}"))
        .arg("+%H:%M")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let text = String::from_utf8(output.stdout).ok()?;
    let (hours, minutes) = text.trim().split_once(':')?;
    Some((hours.parse().ok()?, minutes.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The clock of the Mac that was asked, eight hours behind UTC.
    fn pacific(unix_time: i64) -> Option<(u64, u64)> {
        let minutes = u64::try_from((unix_time - 8 * 3600).rem_euclid(86_400) / 60).ok()?;
        Some((minutes / 60, minutes % 60))
    }

    #[test]
    fn takes_and_shows_what_a_mac_does() {
        for (value, expected) in [
            ("9:41", "9:41"),
            ("09:41", "9:41"),
            ("+9:41", "9:41"),
            ("9:5", "9:05"),
            ("1:1", "1:01"),
            ("9:01", "9:01"),
            ("12:01", "12:01"),
            ("12:30", "12:30"),
            ("13:05", "1:05"),
            ("21:41", "9:41"),
            ("23:59", "11:59"),
            ("23:60", "12:00"),
            ("24:30", "12:30"),
            ("9:60", "10:00"),
            ("1:60", "2:00"),
            ("99:99", "4:39"),
            ("123:45", "3:45"),
            ("9:411", "3:51"),
            ("9:1439", "8:59"),
            ("2007-01-09T09:41:00.000Z", "1:41"),
            ("2007-01-09T09:41:00.000+02:00", "11:41"),
        ] {
            assert_eq!(shown(value, pacific).as_deref(), Some(expected), "{value}");
        }
    }

    #[test]
    fn refuses_what_a_mac_does() {
        for value in [
            "0:05",
            "00:05",
            "0:30",
            "0:0",
            "9:00",
            "09:00",
            "9:0",
            "12:00",
            "24:00",
            "-1:30",
            "9:-5",
            ":",
            "9:",
            ":41",
            "9:41:",
            "9::41",
            "9:4a",
            "a9:41",
            "9.41",
            "941",
            "9:41:30",
            "9:41am",
            "9:41PM",
            "9:41 pm",
            "9:41 AM",
            " 9:41",
            "9:41 ",
            "hello",
            "T09:41",
            "2007-01-09",
            "2007-01-09T09:41",
            "2007-01-09T09:41:00",
            "2007-01-09T09:41Z",
            "2007-01-09T09:41:00Z",
            "2007-01-09T09:41:00+02:00",
            "2007-01-09T09:41:00+0200",
            "2007-01-09 09:41",
            "2007-01-09 09:41:00",
            "20070109T094100Z",
        ] {
            assert_eq!(shown(value, pacific), None, "{value}");
        }
    }

    #[test]
    fn refuses_dates_and_numbers_that_do_not_exist() {
        for value in [
            "2007-02-29T09:41:00.000Z",
            "2007-13-01T09:41:00.000Z",
            "2007-01-09T24:41:00.000Z",
            "2007-01-09T09:41:00.000",
            "2007-01-09T09:41:00.000+2:00",
            "2007-01-09T09:41:00.000+02:60",
            "2007-01-0９T09:41:00.000Z",
            "18446744073709551615:1",
            "99999999999999999999:1",
        ] {
            assert_eq!(shown(value, pacific), None, "{value}");
        }
    }

    #[test]
    fn counts_unix_time_over_leap_years() {
        for (value, expected) in [
            ("1970-01-01T00:00:00.000Z", 0),
            ("2000-02-29T00:00:00.000Z", 951_782_400),
            ("2007-01-09T09:41:00.000Z", 1_168_335_660),
            ("1969-12-31T23:59:59.999-01:00", 3_599),
        ] {
            assert_eq!(unix_time(value), Some(expected), "{value}");
        }
    }

    #[test]
    fn this_computer_has_a_clock() {
        let (hours, minutes) = local_clock(1_168_335_660).unwrap();
        assert!(hours < 24 && minutes < 60);
    }
}
