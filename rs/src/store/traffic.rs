//! Per-minute traffic of each owner (Go's `store/traffic.go`).

use std::path::Path;

use sea_orm::sea_query::OnConflict;
use sea_orm::{ColumnTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, QueryFilter, QueryOrder, Set, Statement, TransactionTrait};
use serde::{Serialize, Serializer};

use super::apps::go_float;
use super::sites::dec;
use super::{Store, traffic_minute};

/// One owner's traffic (`ph-1`, `site-2`, `app-3`) over one minute (minutes since 1970, UTC).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrafficMinute {
    pub owner: String,
    pub minute: i64,
    pub requests: i64,
    pub s4xx: i64,
    pub s5xx: i64,
    /// Seconds.
    pub duration_sum: f64,
    /// The latency histogram, cumulative.
    pub buckets: Vec<f64>,
}

/// A list of floats that serializes like Go's: an integral value has no `.0`.
pub struct GoFloats<'a>(pub &'a [f64]);

impl Serialize for GoFloats<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        struct F<'a>(&'a f64);
        impl Serialize for F<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                go_float(self.0, s)
            }
        }
        s.collect_seq(self.0.iter().map(F))
    }
}

impl TryFrom<traffic_minute::Model> for TrafficMinute {
    type Error = DbErr;
    fn try_from(m: traffic_minute::Model) -> Result<Self, DbErr> {
        Ok(TrafficMinute {
            owner: m.owner,
            minute: m.minute,
            requests: m.requests,
            s4xx: m.s4xx,
            s5xx: m.s5xx,
            duration_sum: m.duration_sum,
            buckets: dec(&m.buckets)?,
        })
    }
}

impl Store {
    /// Adds traffic minutes in one transaction; a minute that exists accumulates.
    pub async fn add_traffic(&self, rows: Vec<TrafficMinute>) -> Result<(), DbErr> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.db.begin().await?;
        for mut r in rows {
            if let Some(old) = traffic_minute::Entity::find_by_id((r.owner.clone(), r.minute)).one(&tx).await? {
                let old = TrafficMinute::try_from(old)?;
                r.requests += old.requests;
                r.s4xx += old.s4xx;
                r.s5xx += old.s5xx;
                r.duration_sum += old.duration_sum;
                for (b, o) in r.buckets.iter_mut().zip(&old.buckets) {
                    *b += o;
                }
            }
            use traffic_minute::Column;
            traffic_minute::Entity::insert(traffic_minute::ActiveModel {
                owner: Set(r.owner),
                minute: Set(r.minute),
                requests: Set(r.requests),
                s4xx: Set(r.s4xx),
                s5xx: Set(r.s5xx),
                duration_sum: Set(r.duration_sum),
                buckets: Set(serde_json::to_string(&GoFloats(&r.buckets)).expect("floats serialize")),
            })
            .on_conflict(
                OnConflict::columns([Column::Owner, Column::Minute])
                    .update_columns([Column::Requests, Column::S4xx, Column::S5xx, Column::DurationSum, Column::Buckets])
                    .to_owned(),
            )
            .exec(&tx)
            .await?;
        }
        tx.commit().await
    }

    /// The traffic minutes from `from_minute` on (inclusive), oldest first; every owner's when
    /// `owner` is empty.
    pub async fn traffic(&self, owner: &str, from_minute: i64) -> Result<Vec<TrafficMinute>, DbErr> {
        use traffic_minute::Column;
        let mut q = traffic_minute::Entity::find().filter(Column::Minute.gte(from_minute));
        if !owner.is_empty() {
            q = q.filter(Column::Owner.eq(owner));
        }
        let rows = q.order_by_asc(Column::Minute).order_by_asc(Column::Owner).all(&self.db).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Deletes the traffic older than `before_minute`.
    pub async fn prune_traffic(&self, before_minute: i64) -> Result<(), DbErr> {
        traffic_minute::Entity::delete_many().filter(traffic_minute::Column::Minute.lt(before_minute)).exec(&self.db).await?;
        Ok(())
    }

    /// Writes a consistent copy of the database (WAL included) to `path`, which must not exist.
    /// The path is bound, never formatted into the SQL.
    pub async fn snapshot(&self, path: &Path) -> Result<(), DbErr> {
        let p = path.to_str().ok_or_else(|| DbErr::Custom("the snapshot path is not valid UTF-8".into()))?;
        self.db.execute_raw(Statement::from_sql_and_values(DbBackend::Sqlite, "VACUUM INTO ?", [p.into()])).await?;
        Ok(())
    }
}
