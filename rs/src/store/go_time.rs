//! The time column type: the text format the Go server (bun) stores in SQLite.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sea_orm::DeriveValueType;
use sea_orm::sea_query::ValueTypeErr;

/// A UTC instant stored as `YYYY-MM-DD HH:MM:SS[.ffffff]+00:00` (trailing zeros of the
/// microseconds trimmed), so `ORDER BY` and the Go server keep working. Any time column
/// must use this type: sqlx's own `DateTime` encoding is RFC 3339 with a `T`. Reading
/// accepts both formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, DeriveValueType)]
#[sea_orm(value_type = "String")]
pub struct GoTime(pub DateTime<Utc>);

/// Go's zero `time.Time` (0001-01-01), what an unset value is in Go.
impl Default for GoTime {
    fn default() -> Self {
        GoTime(DateTime::parse_from_rfc3339("0001-01-01T00:00:00Z").expect("valid").to_utc())
    }
}

impl GoTime {
    /// The current time truncated to microseconds, like Go's `now()`: what a create returns
    /// is exactly what the database reads back.
    pub fn now() -> Self {
        let t = Utc::now();
        t.with_nanosecond(t.nanosecond() / 1000 * 1000).expect("below one second").into()
    }
}

/// A time like Go's JSON encoding of `time.Time` (RFC 3339, UTC, trailing zeros trimmed).
pub fn rfc3339(t: DateTime<Utc>) -> String {
    let base = t.format("%Y-%m-%dT%H:%M:%S");
    let frac = format!("{:09}", t.nanosecond());
    match frac.trim_end_matches('0') {
        "" => format!("{base}Z"),
        f => format!("{base}.{f}Z"),
    }
}

/// JSON uses Go's `time.Time` format; reading accepts every format `FromStr` does.
impl Serialize for GoTime {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&rfc3339(self.0))
    }
}

impl<'de> Deserialize<'de> for GoTime {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(|_| serde::de::Error::custom(format!("invalid time {s:?}")))
    }
}

impl From<DateTime<Utc>> for GoTime {
    fn from(t: DateTime<Utc>) -> Self {
        GoTime(t)
    }
}

impl fmt::Display for GoTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not `duration_trunc`: it overflows for years far from 1970 (Go's zero time).
        let t = self.0;
        let frac = format!("{:06}", t.nanosecond() / 1000);
        let frac = frac.trim_end_matches('0');
        let dot = if frac.is_empty() { "" } else { "." };
        write!(f, "{}{dot}{frac}+00:00", t.format("%Y-%m-%d %H:%M:%S"))
    }
}

impl FromStr for GoTime {
    type Err = ValueTypeErr;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f%:z")
            .or_else(|_| DateTime::parse_from_rfc3339(s))
            .map(|t| GoTime(t.to_utc()))
            .map_err(|_| ValueTypeErr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_has_microsecond_precision() {
        for _ in 0..100 {
            assert_eq!(GoTime::now().0.nanosecond() % 1000, 0);
        }
    }

    #[test]
    fn writes_gos_format() {
        let t = GoTime::now().to_string();
        let (date, rest) = t.split_once(' ').unwrap();
        assert_eq!(date.len(), 10);
        let time = rest.strip_suffix("+00:00").unwrap();
        let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
        assert_eq!(hms.len(), 8);
        assert!(frac.len() <= 6 && !frac.ends_with('0'), "{t}");
    }

    #[test]
    fn default_is_gos_zero_time() {
        assert_eq!(GoTime::default().to_string(), "0001-01-01 00:00:00+00:00");
    }

    #[test]
    fn json_round_trip() {
        let t: GoTime = serde_json::from_str("\"2026-12-18T10:00:00.12Z\"").unwrap();
        assert_eq!(serde_json::to_string(&t).unwrap(), "\"2026-12-18T10:00:00.12Z\"");
        assert!(serde_json::from_str::<GoTime>("\"0001-01-01T00:00:00Z\"").is_ok());
    }

    #[test]
    fn reads_both_formats() {
        for s in ["2026-12-19 00:00:18.643498+00:00", "2026-12-19 00:00:18+00:00", "2026-12-19T00:00:18.643498Z", "2026-12-19 02:00:18+02:00"] {
            let t: GoTime = s.parse().unwrap_or_else(|_| panic!("{s}"));
            assert_eq!(t.0.format("%H").to_string().len(), 2);
        }
        let t: GoTime = "2026-12-19 00:00:18.643498+00:00".parse().unwrap();
        assert_eq!(t.to_string(), "2026-12-19 00:00:18.643498+00:00");
        assert_eq!("2026-12-19 02:00:18+02:00".parse::<GoTime>().unwrap().to_string(), "2026-12-19 00:00:18+00:00");
    }
}
