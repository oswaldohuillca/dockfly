//! Five-field cron expressions (Go's `cron.go`).

use chrono::{DateTime, Datelike, Timelike, Utc};

/// A parsed five-field cron expression (minute, hour, day of month, month, day of week). Each
/// field is a bitmap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Schedule {
    minute: u64,
    hour: u64,
    dom: u64,
    month: u64,
    dow: u64,
    /// As in cron: when both the day of month and the day of week are restricted, matching
    /// either one is enough.
    dom_any: bool,
    dow_any: bool,
}

const FIELDS: [(&str, i64, i64); 5] =
    [("minute", 0, 59), ("hour", 0, 23), ("day of month", 1, 31), ("month", 1, 12), ("day of week", 0, 7)];

impl Schedule {
    /// The errors are in English: the panel shows them as they are. It accepts `*`, values,
    /// ranges (`1-5`), lists (`1,15`) and steps (`*/10`, `0-30/5`).
    pub fn parse(expr: &str) -> Result<Schedule, String> {
        let parts: Vec<&str> = expr.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(format!("expected 5 fields (minute hour day month weekday), got {}", parts.len()));
        }
        let mut bits = [0u64; 5];
        for (i, part) in parts.iter().enumerate() {
            let (name, min, max) = FIELDS[i];
            for item in part.split(',') {
                let (rng, step) = match item.split_once('/') {
                    Some((r, s)) => (r, Some(s)),
                    None => (item, None),
                };
                let (mut lo, mut hi) = (min, max);
                if rng != "*" {
                    let (a, b) = match rng.split_once('-') {
                        Some((a, b)) => (a, Some(b)),
                        None => (rng, None),
                    };
                    lo = a.parse().map_err(|_| format!("{name}: {a:?} is not a number"))?;
                    hi = match (b, step) {
                        (Some(b), _) => b.parse().map_err(|_| format!("{name}: {b:?} is not a number"))?,
                        (None, Some(_)) => max, // "5/10" = from 5 on, every 10
                        (None, None) => lo,
                    };
                }
                let step = match step {
                    Some(s) => match s.parse::<i64>() {
                        Ok(n) if n >= 1 => n,
                        _ => return Err(format!("{name}: the step {s:?} must be a number greater than 0")),
                    },
                    None => 1,
                };
                if lo < min || hi > max || lo > hi {
                    return Err(format!("{name}: {item:?} is outside {min}-{max}"));
                }
                for v in (lo..=hi).step_by(step as usize) {
                    bits[i] |= 1 << v;
                }
            }
        }
        if bits[4] & (1 << 7) != 0 {
            bits[4] |= 1; // 7 is Sunday too
        }
        Ok(Schedule {
            minute: bits[0],
            hour: bits[1],
            dom: bits[2],
            month: bits[3],
            dow: bits[4],
            dom_any: parts[2] == "*",
            dow_any: parts[4] == "*",
        })
    }

    /// Whether the job is due in `t`'s minute.
    pub fn matches(&self, t: DateTime<Utc>) -> bool {
        let has = |bits: u64, v: u32| bits & (1 << v) != 0;
        if !has(self.minute, t.minute()) || !has(self.hour, t.hour()) || !has(self.month, t.month()) {
            return false;
        }
        let (dom, dow) = (has(self.dom, t.day()), has(self.dow, t.weekday().num_days_from_sunday()));
        if !self.dom_any && !self.dow_any {
            return dom || dow;
        }
        dom && dow
    }
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDateTime;

    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap().and_utc()
    }

    #[test]
    fn schedule_like_go() {
        let cases = [
            ("* * * * *", "2026-11-12 08:31", true),
            ("0 3 * * *", "2026-11-12 03:00", true),
            ("0 3 * * *", "2026-11-12 03:01", false),
            ("*/15 * * * *", "2026-11-12 10:45", true),
            ("*/15 * * * *", "2026-11-12 10:50", false),
            ("0 9-17 * * 1-5", "2026-11-12 12:00", true),  // Thursday
            ("0 9-17 * * 1-5", "2026-11-14 12:00", false), // Saturday
            ("0 0 1,15 * *", "2026-11-15 00:00", true),
            ("0 0 * * 7", "2026-11-15 00:00", true),  // 7 = Sunday
            ("0 0 1 * 1", "2026-11-16 00:00", true),  // day 1 OR Monday, as in cron
            ("0 0 1 * 1", "2026-11-17 00:00", false), // neither day 1 nor Monday
            ("5/20 * * * *", "2026-11-12 10:25", true),
        ];
        for (expr, when, want) in cases {
            let s = Schedule::parse(expr).unwrap_or_else(|e| panic!("{expr:?}: {e}"));
            assert_eq!(s.matches(at(when)), want, "{expr:?} at {when}");
        }
    }

    #[test]
    fn schedule_errors_like_go() {
        let cases = [
            ("", "expected 5 fields (minute hour day month weekday), got 0"),
            ("* * * *", "expected 5 fields (minute hour day month weekday), got 4"),
            ("60 * * * *", r#"minute: "60" is outside 0-59"#),
            ("* 24 * * *", r#"hour: "24" is outside 0-23"#),
            ("*/0 * * * *", r#"minute: the step "0" must be a number greater than 0"#),
            ("a * * * *", r#"minute: "a" is not a number"#),
            ("5-1 * * * *", r#"minute: "5-1" is outside 0-59"#),
            ("* * 0 * *", r#"day of month: "0" is outside 1-31"#),
            ("@daily", "expected 5 fields (minute hour day month weekday), got 1"),
            ("1-x * * * *", r#"minute: "x" is not a number"#),
            ("* * * 1-13/2 *", r#"month: "1-13/2" is outside 1-12"#),
            ("* * * * */x", r#"day of week: the step "x" must be a number greater than 0"#),
        ];
        for (expr, want) in cases {
            assert_eq!(Schedule::parse(expr).unwrap_err(), want, "{expr:?}");
        }
    }
}
