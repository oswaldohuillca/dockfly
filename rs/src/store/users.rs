//! Queries on users and API tokens (the Go `internal/store` equivalents).

use chrono::{DurationRound, TimeDelta, Timelike, Utc};
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, DbErr, Statement, EntityTrait, PaginatorTrait, QueryFilter, Set,
    TransactionTrait,
};

use super::{Store, api_token, user};

/// The current time as the Go server stores it (bun's SQLite format: space separator, trailing
/// zeros of the microseconds trimmed, `+00:00`), so `ORDER BY` and the Go server keep working.
/// sqlx would write RFC 3339 with a `T`, so timestamps are always written as this text.
pub(super) fn now_text() -> String {
    let t = Utc::now().duration_trunc(TimeDelta::microseconds(1)).expect("microsecond truncation");
    let frac = format!("{:06}", t.nanosecond() / 1000);
    let frac = frac.trim_end_matches('0');
    let dot = if frac.is_empty() { "" } else { "." };
    format!("{}{dot}{frac}+00:00", t.format("%Y-%m-%d %H:%M:%S"))
}

impl Store {
    pub async fn count_users(&self) -> Result<u64, DbErr> {
        user::Entity::find().count(&self.db).await
    }

    pub async fn create_user(&self, email: &str, name: &str, password_hash: &str, role: &str) -> Result<user::Model, DbErr> {
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO users (email, name, password_hash, role, created_at, session_version, totp_enabled, \
                 totp_last_step, recovery_codes) VALUES (?, ?, ?, ?, ?, 0, FALSE, 0, '[]') RETURNING id",
                [email.into(), name.into(), password_hash.into(), role.into(), now_text().into()],
            ))
            .await?
            .ok_or_else(|| DbErr::RecordNotInserted)?;
        let id: i64 = row.try_get("", "id")?;
        self.user_by_id(id).await?.ok_or(DbErr::RecordNotFound(format!("user {id}")))
    }

    pub async fn user_by_email(&self, email: &str) -> Result<Option<user::Model>, DbErr> {
        user::Entity::find().filter(user::Column::Email.eq(email)).one(&self.db).await
    }

    pub async fn user_by_id(&self, id: i64) -> Result<Option<user::Model>, DbErr> {
        user::Entity::find_by_id(id).one(&self.db).await
    }

    /// Invalidates every session of the user.
    pub async fn bump_session_version(&self, id: i64) -> Result<(), DbErr> {
        user::Entity::update_many()
            .col_expr(user::Column::SessionVersion, Expr::col(user::Column::SessionVersion).add(1))
            .filter(user::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Saves the two-factor settings of `u`.
    pub async fn set_user_totp(&self, u: &user::Model) -> Result<(), DbErr> {
        user::ActiveModel {
            id: sea_orm::Unchanged(u.id),
            totp_secret_enc: Set(u.totp_secret_enc.clone()),
            totp_enabled: Set(u.totp_enabled),
            totp_last_step: Set(u.totp_last_step),
            recovery_codes: Set(u.recovery_codes.clone()),
            ..Default::default()
        }
        .update(&self.db)
        .await?;
        Ok(())
    }

    /// Records the step of an accepted code. It returns false if that step (or
    /// a later one) was already used: two concurrent requests with the same
    /// code cannot both get in.
    pub async fn advance_totp_step(&self, user_id: i64, step: i64) -> Result<bool, DbErr> {
        let res = user::Entity::update_many()
            .col_expr(user::Column::TotpLastStep, Expr::value(step))
            .filter(user::Column::Id.eq(user_id))
            .filter(user::Column::TotpLastStep.lt(step))
            .exec(&self.db)
            .await?;
        Ok(res.rows_affected == 1)
    }

    /// Spends a recovery code (looked up by its hash).
    pub async fn use_recovery_code(&self, user_id: i64, hash: &str) -> Result<bool, DbErr> {
        let tx = self.db.begin().await?;
        let Some(u) = user::Entity::find_by_id(user_id).one(&tx).await? else {
            return Err(DbErr::RecordNotFound(format!("user {user_id}")));
        };
        let mut codes = recovery_codes(&u);
        let Some(i) = codes.iter().position(|c| c == hash) else { return Ok(false) };
        codes.remove(i);
        user::ActiveModel {
            id: sea_orm::Unchanged(user_id),
            recovery_codes: Set(serde_json::to_string(&codes).expect("strings serialize")),
            ..Default::default()
        }
        .update(&tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn api_token_by_hash(&self, hash: &str) -> Result<Option<api_token::Model>, DbErr> {
        api_token::Entity::find().filter(api_token::Column::TokenHash.eq(hash)).one(&self.db).await
    }

    pub async fn touch_api_token(&self, id: i64) -> Result<(), DbErr> {
        api_token::Entity::update_many()
            .col_expr(api_token::Column::LastUsedAt, Expr::value(now_text()))
            .filter(api_token::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        Ok(())
    }
}

/// The hashes of the user's unused recovery codes.
pub fn recovery_codes(u: &user::Model) -> Vec<String> {
    serde_json::from_str(&u.recovery_codes).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_text_matches_gos_format() {
        let t = now_text();
        let (date, rest) = t.split_once(' ').unwrap();
        assert_eq!(date.len(), 10);
        let time = rest.strip_suffix("+00:00").unwrap();
        let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
        assert_eq!(hms.len(), 8);
        assert!(frac.len() <= 6 && !frac.ends_with('0'), "{t}");
    }
}
