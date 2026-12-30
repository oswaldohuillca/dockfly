//! Traffic charts (Go's `internal/api/traffic.go`): `GET /traffic` sums up the last 24 hours of
//! every owner, `GET /traffic/{owner}` charts one proxy host, redirect, site or app.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::AppState;
use super::errors::{ApiError, internal};
use crate::traffic::{self, LATENCY_BUCKETS, OwnerSummary, Point, Totals};

const INVALID_OWNER: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "traffic_invalid_owner", "Invalid owner");
const INVALID_RANGE: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "traffic_invalid_range", "Invalid range: use 1h, 24h or 7d");

pub fn routes() -> Router<AppState> {
    Router::new().route("/traffic", get(summary)).route("/traffic/{owner}", get(chart))
}

/// `^(ph|site|app|rd)-[0-9]+$|^previews$`.
fn valid_owner(owner: &str) -> bool {
    owner == "previews"
        || ["ph-", "site-", "app-", "rd-"]
            .iter()
            .any(|p| owner.strip_prefix(p).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
}

/// The total span of a chart and the width of each bar.
fn range(name: &str) -> Option<(i64, i64)> {
    Some(match name {
        "1h" => (3600, 60),
        "24h" => (24 * 3600, 30 * 60),
        "7d" => (7 * 24 * 3600, 4 * 3600),
        _ => return None,
    })
}

fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).expect("a current time is in range")
}

/// Keys in Go's order (a `map[string]any`, sorted).
#[derive(Serialize)]
struct Chart {
    points: Vec<Point>,
    step_seconds: i64,
    totals: Totals,
}

async fn chart(
    State(st): State<AppState>,
    Path(owner): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Json<Chart>, ApiError> {
    if !valid_owner(&owner) {
        return Err(INVALID_OWNER);
    }
    let name = url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(k, _)| k == "range")
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "24h".into());
    let (span, step) = range(&name).ok_or(INVALID_RANGE)?;
    let n = span / step;
    // Bars start on a multiple of the step, so they don't jump on a refresh.
    let end = (Utc::now().timestamp().div_euclid(step) + 1) * step;
    let from = end - n * step;
    let rows = st.store.traffic(&owner, from.div_euclid(60)).await.map_err(internal)?;
    let (points, totals) = traffic::series(&rows, at(from), Duration::from_secs(step as u64), n as usize, &LATENCY_BUCKETS);
    Ok(Json(Chart { points, step_seconds: step, totals }))
}

async fn summary(State(st): State<AppState>) -> Result<Json<BTreeMap<String, OwnerSummary>>, ApiError> {
    let end = (Utc::now().timestamp().div_euclid(3600) + 1) * 3600;
    let from = end - 24 * 3600;
    let rows = st.store.traffic("", from.div_euclid(60)).await.map_err(internal)?;
    Ok(Json(traffic::summaries(&rows, at(from), 24, &LATENCY_BUCKETS)))
}

impl AppState {
    /// Starts the minute collector and the pruning (only with the proxy on); they stop with the
    /// proxy.
    pub fn start_traffic(&self) {
        let stop = tokio_util::sync::CancellationToken::new();
        let mut stopped = self.acme_stop.subscribe();
        let token = stop.clone();
        tokio::spawn(async move {
            let _ = stopped.wait_for(|v| *v).await;
            token.cancel();
        });
        tokio::spawn(traffic::run(self.meter.clone(), self.store.clone(), stop));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_and_ranges() {
        for ok in ["ph-1", "site-22", "app-3", "rd-4", "previews"] {
            assert!(valid_owner(ok), "{ok}");
        }
        for bad in ["x-1", "ph-", "ph-1x", "ph--1", "ph-1\n", "Previews", "", "st-1", "app-١"] {
            assert!(!valid_owner(bad), "{bad:?}");
        }
        assert_eq!(range("1h"), Some((3600, 60)));
        assert_eq!(range("2h"), None);
    }
}
