//! Times in the form that Apple's tools and web formats use.

/// A time as `2026-12-31T08:48:51.120Z`.
// Split Unix days into Gregorian 400-year eras starting in March, keeping
// leap days at the end of the year. 719468 days separate that epoch and 1970.
pub(crate) fn utc_millis(ms: u64) -> String {
    let days = ms / 86_400_000 + 719_468;
    let era = days / 146_097;
    let day = days % 146_097;
    let year = (day - day / 1460 + day / 36524 - day / 146_096) / 365;
    let ordinal = day - (365 * year + year / 4 - year / 100);
    let march_month = (5 * ordinal + 2) / 153;
    let date = ordinal - (153 * march_month + 2) / 5 + 1;
    let month = (march_month + 2) % 12 + 1;
    let year = era * 400 + year + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000 % 24,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// A time as `2026-12-31T08:48:51Z`.
pub(crate) fn utc_seconds(seconds: u64) -> String {
    let text = utc_millis(seconds.saturating_mul(1000));
    text.replace(".000Z", "Z")
}

#[cfg(test)]
mod tests {
    use super::{utc_millis, utc_seconds};

    #[test]
    fn times_match_the_calendar() {
        assert_eq!(utc_seconds(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_seconds(1_798_706_931), "2026-12-31T08:48:51Z");
        assert_eq!(utc_seconds(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_millis(951_868_800_007), "2000-03-01T00:00:00.007Z");
    }
}
