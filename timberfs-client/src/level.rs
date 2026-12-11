use std::time::{SystemTime, UNIX_EPOCH};

/// How serious a line is. It is written into the line by [`stamp`], and
/// picks the priority of a line that falls back to stderr under systemd.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        }
    }

    /// The syslog priority journald reads from a `<N>` prefix on stderr.
    pub(crate) fn syslog(self) -> u8 {
        match self {
            Level::Error => 3,
            Level::Warn => 4,
            Level::Info => 6,
            Level::Debug | Level::Trace => 7,
        }
    }
}

/// One entry in the format timberfs indexes by: the time now in UTC to the
/// millisecond, the level, the message, and a newline.
///
/// ```text
/// 2026-12-11T10:11:12.123Z  INFO order placed order=42
/// ```
///
/// A message of several lines is one entry, and its continuation lines
/// should not start with a timestamp. A final newline in `message` is not
/// doubled.
pub fn stamp(level: Level, message: &str) -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    format!(
        "{} {:>5} {}\n",
        utc(ms),
        level.as_str(),
        message.strip_suffix('\n').unwrap_or(message)
    )
}

/// Unix milliseconds as `2026-12-11T10:11:12.123Z`.
fn utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (year, month, day) = civil((secs / 86400) as i64);
    let of_day = secs % 86400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60,
        ms % 1000
    )
}

/// The proleptic Gregorian date `days` after 1970-01-01, as year, month
/// and day (Howard Hinnant's `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn milliseconds_are_written_as_a_utc_date_and_time() {
        for (ms, text) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (1_767_323_045_123, "2026-01-02T03:04:05.123Z"),
            // A leap day, the day after it, and a century that is not one.
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (951_868_799_999, "2000-02-29T23:59:59.999Z"),
            (951_868_800_000, "2000-03-01T00:00:00.000Z"),
            (4_076_006_399_000, "2099-02-28T23:59:59.000Z"),
            (4_076_006_400_000, "2099-03-01T00:00:00.000Z"),
            (4_107_542_400_000, "2100-03-01T00:00:00.000Z"),
        ] {
            assert_eq!(utc(ms), text);
        }
    }

    #[test]
    fn a_stamped_entry_is_time_level_message_and_one_newline() {
        let line = stamp(Level::Warn, "low stock\n");
        assert_eq!(line.as_bytes()[4], b'-');
        assert_eq!(line.as_bytes()[23], b'Z');
        assert!(line[24..].starts_with("  WARN low stock\n"), "{line:?}");
        assert!(line.ends_with("stock\n") && !line.ends_with("\n\n"));
    }
}
