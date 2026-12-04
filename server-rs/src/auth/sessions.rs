//! Accounts and refresh tokens in Postgres. A refresh token is 32 random bytes
//! in an HttpOnly cookie; the database keeps only its SHA-256. Every refresh
//! swaps it for a new one in the same family; presenting an already used one
//! (outside a short grace for tabs racing each other) means it leaked, and
//! revokes the family.

use super::jwt::{IdClaims, b64url};
use crate::db::{DbPool, Error};
use rand::RngExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use deadpool_postgres::GenericClient;
use tokio_postgres::Row;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub email_verified: bool,
}

fn to_user(r: &Row) -> User {
    User {
        id: r.get::<_, i64>("id").to_string(),
        name: r.get("display_name"),
        email: r.get("email"),
        email_verified: r.get("email_verified"),
    }
}

fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn user_agent(ua: Option<&str>) -> Option<String> {
    ua.map(|s| crate::poll::js_slice(s, 256).to_string())
}

/// Creates the account on first login, refreshes its profile on every login.
pub async fn upsert_user(pool: &DbPool, c: &IdClaims) -> Result<User, Error> {
    let name = c.name.clone().filter(|n| !n.is_empty()).or_else(|| c.preferred_username.clone().filter(|n| !n.is_empty()));
    let row = pool
        .get()
        .await?
        .query_one(
            "INSERT INTO users (authentik_sub, email, email_verified, display_name, last_login_at)
             VALUES ($1, $2, $3, $4, now())
             ON CONFLICT (authentik_sub) DO UPDATE SET
               email = EXCLUDED.email,
               email_verified = EXCLUDED.email_verified,
               display_name = EXCLUDED.display_name,
               last_login_at = now()
             RETURNING id, display_name, email, email_verified",
            &[&c.sub, &c.email, &(c.email_verified == Some(true)), &name],
        )
        .await?;
    Ok(to_user(&row))
}

async fn insert_token(db: &impl GenericClient, user_id: &str, family: &str, ttl_days: u32, ua: Option<String>) -> Result<String, Error> {
    let token = b64url(rand::rng().random::<[u8; 32]>());
    let user_id: i64 = user_id.parse()?;
    db.execute(
        "INSERT INTO refresh_tokens (user_id, family_id, token_hash, expires_at, user_agent)
         VALUES ($1, $2::text::uuid, $3, now() + make_interval(days => $4), $5)",
        &[&user_id, &family, &hash(&token), &(ttl_days as i32), &ua],
    )
    .await?;
    Ok(token)
}

/// A new family (one login on one device).
pub async fn issue_refresh(pool: &DbPool, user_id: &str, ttl_days: u32, ua: Option<&str>) -> Result<String, Error> {
    insert_token(&pool.get().await?, user_id, &uuid::Uuid::new_v4().to_string(), ttl_days, user_agent(ua)).await
}

#[derive(Debug, PartialEq)]
pub enum RotateError {
    Unknown,
    Expired,
    Reused,
}

/// Swaps a refresh token for a new one, or says why not.
pub async fn rotate_refresh(
    pool: &DbPool,
    token: &str,
    ttl_days: u32,
    grace_sec: f64,
    ua: Option<&str>,
) -> Result<Result<(User, String), RotateError>, Error> {
    let mut client = pool.get().await?;
    let tx = client.transaction().await?;
    let row = tx
        .query_opt(
            "SELECT rt.id AS token_id, rt.family_id::text AS family_id, rt.revoked_at IS NOT NULL AS revoked,
                    rt.expires_at < now() AS expired, rt.used_at IS NOT NULL AS used,
                    rt.used_at > now() - make_interval(secs => $2) AS in_grace,
                    u.id, u.display_name, u.email, u.email_verified
             FROM refresh_tokens rt JOIN users u ON u.id = rt.user_id
             WHERE rt.token_hash = $1
             FOR UPDATE OF rt",
            &[&hash(token), &grace_sec],
        )
        .await?;
    let Some(row) = row else { return Ok(Err(RotateError::Unknown)) };
    if row.get::<_, bool>("revoked") || row.get::<_, bool>("expired") {
        return Ok(Err(RotateError::Expired));
    }
    let family: String = row.get("family_id");
    let used: bool = row.get("used");
    if used && !row.get::<_, Option<bool>>("in_grace").unwrap_or(false) {
        tx.execute(
            "UPDATE refresh_tokens SET revoked_at = now() WHERE family_id = $1::text::uuid AND revoked_at IS NULL",
            &[&family],
        )
        .await?;
        tx.commit().await?;
        return Ok(Err(RotateError::Reused));
    }
    if !used {
        tx.execute("UPDATE refresh_tokens SET used_at = now() WHERE id = $1", &[&row.get::<_, i64>("token_id")]).await?;
    }
    let user = to_user(&row);
    let next = insert_token(&tx, &user.id, &family, ttl_days, user_agent(ua)).await?;
    tx.commit().await?;
    Ok(Ok((user, next)))
}

/// Logs this device out: revokes the token's whole family.
pub async fn revoke_refresh(pool: &DbPool, token: &str) -> Result<(), Error> {
    pool.get()
        .await?
        .execute(
            "UPDATE refresh_tokens SET revoked_at = now()
             WHERE revoked_at IS NULL
               AND family_id = (SELECT family_id FROM refresh_tokens WHERE token_hash = $1)",
            &[&hash(token)],
        )
        .await?;
    Ok(())
}

/// Drops tokens that expired or were revoked more than a day ago.
pub async fn prune_refresh(pool: &DbPool) -> Result<u64, Error> {
    Ok(pool
        .get()
        .await?
        .execute(
            "DELETE FROM refresh_tokens WHERE expires_at < now() - interval '1 day' OR revoked_at < now() - interval '1 day'",
            &[],
        )
        .await?)
}
