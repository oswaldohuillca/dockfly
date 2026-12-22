//! Traffic of each proxy host, site and app, kept minute by minute (Go's `internal/traffic`).
//!
//! Go scraped Traefik's `/metrics`; the Rust proxy counts in-process: it calls `Meter::record` once
//! per request and the collector takes (swaps out) the counters every minute, so there is no
//! baseline, no delta and no Prometheus parser.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::store::go_time::GoTime;
use crate::store::{Store, TrafficMinute, go_float};

/// How long the traffic is kept.
const RETENTION_MINUTES: i64 = 7 * 24 * 60;

/// Upper bounds, in seconds, of the latency histogram (the last bucket, `+Inf`, is implicit).
pub const LATENCY_BUCKETS: [f64; 11] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

/// An owner's counters since the last take.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Counters {
    pub requests: i64,
    pub s4xx: i64,
    pub s5xx: i64,
    /// `buckets[i]` counts the requests that took <= `LATENCY_BUCKETS[i]` (cumulative, as in
    /// Prometheus); the last one is `+Inf`.
    pub buckets: Vec<f64>,
    /// Seconds.
    pub sum: f64,
}

/// The counters the proxy feeds and the collector empties.
#[derive(Default)]
pub struct Meter {
    // shortcut: one lock for every owner, shard it if requests per second drop measurably.
    owners: Mutex<HashMap<String, Counters>>,
}

impl Meter {
    /// Counts a request. `status` is `None` when no response was written: it still counts as a
    /// request, in no class.
    pub fn record(&self, owner: &str, status: Option<u16>, secs: f64) {
        let mut owners = self.owners.lock().unwrap_or_else(|e| e.into_inner());
        let c = owners.entry(owner.to_string()).or_default();
        if c.buckets.is_empty() {
            c.buckets = vec![0.0; LATENCY_BUCKETS.len() + 1];
        }
        c.requests += 1;
        match status {
            Some(400..=499) => c.s4xx += 1,
            Some(500..=599) => c.s5xx += 1,
            _ => {}
        }
        c.sum += secs;
        for (i, bound) in LATENCY_BUCKETS.iter().enumerate() {
            if secs <= *bound {
                c.buckets[i] += 1.0;
            }
        }
        *c.buckets.last_mut().expect("the +Inf bucket exists") += 1.0;
    }

    /// Swaps out everything counted so far.
    pub fn take(&self) -> HashMap<String, Counters> {
        std::mem::take(&mut *self.owners.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Maps a router name ("ph-3-secure") to the owner that generated it ("ph-3").
pub fn owner(router: &str) -> Option<&str> {
    let name = router.strip_suffix("-secure").unwrap_or(router);
    // Protected previews have one router per host (preview-1-<host>): they count together.
    if name.starts_with("preview-") {
        return Some("previews");
    }
    // Custom locations (ph-3-loc0, site-2-loc1) count as their proxy host or their site.
    let name = match name.rfind("-loc") {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    };
    if name.is_empty() { None } else { Some(name) }
}

/// Estimates quantile `q` (0.5, 0.95...) of a cumulative histogram, interpolating inside the bucket
/// the way Prometheus does. Seconds.
pub fn quantile(q: f64, buckets: &[f64], bounds: &[f64]) -> f64 {
    let (Some(&total), Some(&last_bound)) = (buckets.last(), bounds.last()) else { return 0.0 };
    if total <= 0.0 {
        return 0.0;
    }
    let rank = q * total;
    let (mut prev_count, mut prev_bound) = (0.0, 0.0);
    for (i, &count) in buckets.iter().enumerate() {
        if count >= rank {
            if i >= bounds.len() {
                // In +Inf: the most that can be said is the last bound.
                return last_bound;
            }
            let in_bucket = count - prev_count;
            if in_bucket <= 0.0 {
                return bounds[i];
            }
            return prev_bound + (bounds[i] - prev_bound) * (rank - prev_count) / in_bucket;
        }
        prev_count = count;
        if i < bounds.len() {
            prev_bound = bounds[i];
        }
    }
    last_bound
}

/// The traffic of one interval of a chart.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Point {
    pub t: GoTime,
    pub requests: i64,
    pub s4xx: i64,
    pub s5xx: i64,
    /// Latency in milliseconds (0 when there are no requests).
    #[serde(serialize_with = "go_float")]
    pub p50_ms: f64,
    #[serde(serialize_with = "go_float")]
    pub p95_ms: f64,
}

/// Summarizes a period.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Totals {
    pub requests: i64,
    pub s4xx: i64,
    pub s5xx: i64,
    #[serde(serialize_with = "go_float")]
    pub p50_ms: f64,
    #[serde(serialize_with = "go_float")]
    pub p95_ms: f64,
    #[serde(serialize_with = "go_float")]
    pub avg_ms: f64,
}

#[derive(Default)]
struct Acc {
    requests: i64,
    s4xx: i64,
    s5xx: i64,
    sum: f64,
    buckets: Vec<f64>,
}

impl Acc {
    fn add(&mut self, r: &TrafficMinute) {
        self.requests += r.requests;
        self.s4xx += r.s4xx;
        self.s5xx += r.s5xx;
        self.sum += r.duration_sum;
        if self.buckets.len() < r.buckets.len() {
            self.buckets.resize(r.buckets.len(), 0.0);
        }
        for (i, v) in r.buckets.iter().enumerate() {
            self.buckets[i] += v;
        }
    }

    fn totals(&self, bounds: &[f64]) -> Totals {
        let mut t = Totals { requests: self.requests, s4xx: self.s4xx, s5xx: self.s5xx, ..Default::default() };
        if self.requests > 0 {
            t.p50_ms = quantile(0.5, &self.buckets, bounds) * 1000.0;
            t.p95_ms = quantile(0.95, &self.buckets, bounds) * 1000.0;
            t.avg_ms = self.sum / self.requests as f64 * 1000.0;
        }
        t
    }
}

/// Spreads the minutes over `n` equal intervals starting at `from`, and also returns the total for
/// the period.
pub fn series(rows: &[TrafficMinute], from: DateTime<Utc>, step: Duration, n: usize, bounds: &[f64]) -> (Vec<Point>, Totals) {
    series_of(rows.iter(), from, step, n, bounds)
}

fn series_of<'a>(rows: impl Iterator<Item = &'a TrafficMinute>, from: DateTime<Utc>, step: Duration, n: usize, bounds: &[f64]) -> (Vec<Point>, Totals) {
    let mut accs: Vec<Acc> = (0..n).map(|_| Acc::default()).collect();
    let mut all = Acc::default();
    let start = from.timestamp().div_euclid(60);
    // Go divides the instant (rounding toward zero) the same way.
    let step_min = ((step.as_secs() / 60) as i64).max(1);
    for r in rows {
        let i = (r.minute - start) / step_min;
        if i < 0 || i >= n as i64 {
            continue;
        }
        accs[i as usize].add(r);
        all.add(r);
    }
    let points = accs
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let t = a.totals(bounds);
            let at = from + chrono::TimeDelta::seconds(step.as_secs() as i64 * i as i64);
            Point { t: at.into(), requests: t.requests, s4xx: t.s4xx, s5xx: t.s5xx, p50_ms: t.p50_ms, p95_ms: t.p95_ms }
        })
        .collect();
    (points, all.totals(bounds))
}

/// An owner's summary for the lists.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OwnerSummary {
    #[serde(flatten)]
    pub totals: Totals,
    /// The requests of each hour (from the oldest to the current).
    pub spark: Vec<i64>,
}

/// Summarizes each owner's traffic over `hours` hours starting at `from`.
pub fn summaries(rows: &[TrafficMinute], from: DateTime<Utc>, hours: usize, bounds: &[f64]) -> BTreeMap<String, OwnerSummary> {
    let mut by_owner: BTreeMap<&str, Vec<&TrafficMinute>> = BTreeMap::new();
    for r in rows {
        by_owner.entry(r.owner.as_str()).or_default().push(r);
    }
    by_owner
        .into_iter()
        .map(|(owner, list)| {
            let (points, totals) = series_of(list.into_iter(), from, Duration::from_secs(3600), hours, bounds);
            (owner.to_string(), OwnerSummary { totals, spark: points.iter().map(|p| p.requests).collect() })
        })
        .collect()
}

/// Stores what the meter counted as the minute that just ended (`now / 60 - 1`); two takes in one
/// minute add up in the store.
pub async fn collect(meter: &Meter, store: &Store, now: DateTime<Utc>) -> anyhow::Result<()> {
    let minute = now.timestamp().div_euclid(60) - 1;
    let rows: Vec<TrafficMinute> = meter
        .take()
        .into_iter()
        .filter(|(_, c)| c.requests > 0)
        .map(|(owner, c)| TrafficMinute {
            owner,
            minute,
            requests: c.requests,
            s4xx: c.s4xx,
            s5xx: c.s5xx,
            duration_sum: c.sum,
            buckets: c.buckets,
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    store.add_traffic(rows).await?;
    Ok(())
}

/// Collects every minute (the first tick comes after one minute) and prunes every hour, until
/// `stop` is cancelled.
pub async fn run(meter: Arc<Meter>, store: Arc<Store>, stop: CancellationToken) {
    let mut collect_tick = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(60), Duration::from_secs(60));
    let mut prune_tick = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(3600), Duration::from_secs(3600));
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = prune_tick.tick() => {
                let before = Utc::now().timestamp().div_euclid(60) - RETENTION_MINUTES;
                if let Err(e) = store.prune_traffic(before).await {
                    tracing::debug!("pruning the traffic: {e}");
                }
            }
            _ = collect_tick.tick() => {
                if let Err(e) = collect(&meter, &store, Utc::now()).await {
                    tracing::debug!("storing the traffic: {e}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339).unwrap().to_utc()
    }

    fn row(owner: &str, minute: i64, requests: i64, buckets: &[f64]) -> TrafficMinute {
        TrafficMinute { owner: owner.into(), minute, requests, s4xx: 0, s5xx: 0, duration_sum: 0.0, buckets: buckets.to_vec() }
    }

    #[test]
    fn meter_counts_like_traefik() {
        let m = Meter::default();
        m.record("ph-1", Some(200), 0.07);
        m.record("ph-1", Some(404), 0.07);
        m.record("ph-1", Some(503), 0.07);
        m.record("ph-1", None, 0.07);
        let got = m.take();
        let c = &got["ph-1"];
        assert_eq!((c.requests, c.s4xx, c.s5xx), (4, 1, 1));
        // 0.07 s is above 0.05 and falls in 0.1 and every bound above it, and +Inf.
        let mut want = vec![0.0; 12];
        want[4..].fill(4.0);
        assert_eq!(c.buckets, want);
        assert!((c.sum - 0.28).abs() < 1e-9, "{}", c.sum);
        assert!(m.take().is_empty());
    }

    #[test]
    fn meter_take_is_atomic() {
        let m = Arc::new(Meter::default());
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let taker = {
            let (m, done) = (m.clone(), done.clone());
            std::thread::spawn(move || {
                let mut total = 0;
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    total += m.take().values().map(|c| c.requests).sum::<i64>();
                }
                total
            })
        };
        let writers: Vec<_> = (0..8)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        m.record("app-1", Some(200), 0.01);
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let taken = taker.join().unwrap();
        let rest: i64 = m.take().values().map(|c| c.requests).sum();
        assert_eq!(taken + rest, 80_000);
    }

    #[tokio::test]
    async fn collector_assigns_the_previous_minute() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).await.unwrap();
        let meter = Meter::default();
        let now = at("2026-10-20T12:00:30Z");
        for _ in 0..42 {
            meter.record("app-4", Some(200), 0.07);
        }
        collect(&meter, &store, now + chrono::TimeDelta::seconds(60)).await.unwrap();
        // Two takes in the same minute (for example after a restart) add up.
        for _ in 0..8 {
            meter.record("app-4", Some(200), 0.07);
        }
        collect(&meter, &store, now + chrono::TimeDelta::seconds(70)).await.unwrap();
        // An empty take stores nothing.
        collect(&meter, &store, now + chrono::TimeDelta::seconds(80)).await.unwrap();

        let rows = store.traffic("app-4", 0).await.unwrap();
        assert_eq!(rows.len(), 1, "{}", rows.len());
        assert_eq!((rows[0].requests, rows[0].minute), (50, now.timestamp() / 60));
        assert_eq!(rows[0].buckets[4], 50.0);
        store.prune_traffic(now.timestamp() / 60 + 1).await.unwrap();
        assert!(store.traffic("", 0).await.unwrap().is_empty());
    }

    #[test]
    fn owner_of_a_router() {
        for (router, want) in [
            ("ph-3-secure", Some("ph-3")),
            ("ph-3-loc0-secure", Some("ph-3")),
            ("site-2-loc1", Some("site-2")),
            ("preview-1-feature-local--web.pv.test", Some("previews")),
            ("previews-secure", Some("previews")),
            ("app-4", Some("app-4")),
            ("rd-5-secure", Some("rd-5")),
            ("", None),
        ] {
            assert_eq!(owner(router), want, "{router:?}");
        }
    }

    #[test]
    fn quantile_interpolates() {
        let bounds = [0.1, 0.5];
        let buckets = [50.0, 60.0, 60.0];
        // 50 out of 60 below 0.1 s: the median falls inside the first bucket.
        assert!((quantile(0.5, &buckets, &bounds) - 0.06).abs() < 1e-9);
        let p95 = quantile(0.95, &buckets, &bounds);
        assert!(p95 > 0.1 && p95 <= 0.5, "{p95}");
        assert_eq!(quantile(0.95, &[0.0, 0.0, 0.0], &bounds), 0.0);
        // Everything past the last bound can only be said to be at it.
        assert_eq!(quantile(0.99, &[0.0, 0.0, 10.0], &bounds), 0.5);
    }

    #[test]
    fn series_and_summaries() {
        let from = at("2026-10-20T10:00:00Z");
        let m = from.timestamp() / 60;
        let b = [0.1, 0.5];
        let ph_rows = || {
            let mut r1 = row("ph-1", m, 10, &[10.0, 10.0, 10.0]);
            r1.s5xx = 1;
            r1.duration_sum = 1.0;
            let mut r2 = row("ph-1", m + 30, 20, &[0.0, 20.0, 20.0]);
            r2.s4xx = 2;
            r2.duration_sum = 4.0;
            let mut r3 = row("ph-1", m + 61, 5, &[5.0, 5.0, 5.0]);
            r3.duration_sum = 0.5;
            let far = row("ph-1", m + 500, 99, &[]); // out of range
            vec![r1, r2, r3, far]
        };
        let ph = ph_rows();

        let (points, totals) = series(&ph, from, Duration::from_secs(3600), 2, &b);
        assert_eq!(points.len(), 2);
        assert_eq!((points[0].requests, points[0].s4xx, points[0].s5xx, points[1].requests), (30, 2, 1, 5));
        assert_eq!(totals.requests, 35);
        assert!((totals.avg_ms - 5.5 / 35.0 * 1000.0).abs() < 1e-6, "{totals:?}");
        assert!(points[0].p50_ms > 0.0 && points[0].p95_ms >= points[0].p50_ms, "{:?}", points[0]);
        assert_eq!(points[1].t.0, from + chrono::TimeDelta::hours(1));

        let mut all = ph_rows();
        all.push(row("site-2", m + 5, 7, &[7.0, 7.0, 7.0]));
        let sums = summaries(&all, from, 2, &b);
        assert_eq!(sums.len(), 2);
        assert_eq!(sums["site-2"].totals.requests, 7);
        assert_eq!(sums["ph-1"].spark, [30, 5]);
        // The totals sit beside `spark` in the JSON, as Go's embedded struct.
        let json = serde_json::to_value(&sums["site-2"]).unwrap();
        assert_eq!(json["requests"], 7);
        assert!(json["spark"].is_array() && json["p50_ms"].is_number());
    }
}
