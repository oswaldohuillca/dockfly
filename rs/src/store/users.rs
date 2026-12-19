//! Queries on users and API tokens (the Go `internal/store` equivalents).

use chrono::{DateTime, DurationRound, TimeDelta, Timelike, Utc};
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, DbErr, Statement, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};

use super::{Store, api_token, setting, user};

/// The current time as the Go server stores it (bun's SQLite format: space separator, trailing
/// zeros of the microseconds trimmed, `+00:00`), so `ORDER BY` and the Go server keep working.
/// sqlx would write RFC 3339 with a `T`, so timestamps are always written as this text.
pub(super) fn now_text() -> String {
    go_text(Utc::now())
}

/// `t` in the same text format.
fn go_text(t: DateTime<Utc>) -> String {
    let t = t.duration_trunc(TimeDelta::microseconds(1)).expect("microsecond truncation");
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

    pub async fn list_users(&self) -> Result<Vec<user::Model>, DbErr> {
        user::Entity::find().order_by_asc(user::Column::Id).all(&self.db).await
    }

    /// Changes the name and the role.
    pub async fn update_user_profile(&self, id: i64, name: &str, role: &str) -> Result<(), DbErr> {
        let res = user::Entity::update_many()
            .col_expr(user::Column::Name, Expr::value(name))
            .col_expr(user::Column::Role, Expr::value(role))
            .filter(user::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "user", id)
    }

    pub async fn delete_user(&self, id: i64) -> Result<(), DbErr> {
        let res = user::Entity::delete_by_id(id).exec(&self.db).await?;
        must_affect(res.rows_affected, "user", id)
    }

    /// The administrators whose account is already activated.
    pub async fn count_admins(&self) -> Result<u64, DbErr> {
        user::Entity::find()
            .filter(user::Column::Role.eq("admin"))
            .filter(user::Column::PasswordHash.ne(""))
            .count(&self.db)
            .await
    }

    /// Changes the password and bumps the session version (which logs out the
    /// other sessions). It returns the new version.
    pub async fn set_password(&self, id: i64, hash: &str) -> Result<i64, DbErr> {
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE users SET password_hash = ?, session_version = session_version + 1 WHERE id = ? \
                 RETURNING session_version",
                [hash.into(), id.into()],
            ))
            .await?
            .ok_or_else(|| DbErr::RecordNotFound(format!("user {id}")))?;
        row.try_get("", "session_version")
    }

    /// The value of a setting, empty if it is not set.
    pub async fn get_setting(&self, key: &str) -> Result<String, DbErr> {
        Ok(setting::Entity::find_by_id(key).one(&self.db).await?.map(|s| s.value).unwrap_or_default())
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

    /// Stores a new token (by its hash); it expires in `expires_days` days, never if 0.
    pub async fn create_api_token(
        &self,
        user_id: i64,
        name: &str,
        token_hash: &str,
        prefix: &str,
        role: &str,
        expires_days: i64,
    ) -> Result<api_token::Model, DbErr> {
        let expires = (expires_days > 0).then(|| go_text((Utc::now() + TimeDelta::days(expires_days)).duration_trunc(TimeDelta::seconds(1)).expect("second truncation")));
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO api_tokens (user_id, name, token_hash, prefix, role, expires_at, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
                [user_id.into(), name.into(), token_hash.into(), prefix.into(), role.into(), expires.into(), now_text().into()],
            ))
            .await?
            .ok_or(DbErr::RecordNotInserted)?;
        let id: i64 = row.try_get("", "id")?;
        api_token::Entity::find_by_id(id).one(&self.db).await?.ok_or(DbErr::RecordNotFound(format!("token {id}")))
    }

    /// The user's tokens, newest first.
    pub async fn list_api_tokens(&self, user_id: i64) -> Result<Vec<api_token::Model>, DbErr> {
        api_token::Entity::find()
            .filter(api_token::Column::UserId.eq(user_id))
            .order_by_desc(api_token::Column::Id)
            .all(&self.db)
            .await
    }

    pub async fn delete_api_token(&self, user_id: i64, id: i64) -> Result<(), DbErr> {
        let res = api_token::Entity::delete_many()
            .filter(api_token::Column::Id.eq(id))
            .filter(api_token::Column::UserId.eq(user_id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "token", id)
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

/// Fails with `RecordNotFound` if a change touched no row.
fn must_affect(rows: u64, what: &str, id: i64) -> Result<(), DbErr> {
    if rows == 0 { Err(DbErr::RecordNotFound(format!("{what} {id}"))) } else { Ok(()) }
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
