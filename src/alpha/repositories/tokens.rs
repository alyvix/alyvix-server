// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Personal access tokens. A token is 256 random bits behind a prefix; it is shown once, when it
//! is made, and only its SHA-256 is stored. A token has one role, one tenant or all of them, an
//! expiry, and it can be revoked.

use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ActiveValue, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use sha2::{Digest, Sha256};

use crate::alpha::entities::access_tokens::{ActiveModel, Column, Entity, Model};
use crate::alpha::entities::enums::TokenRole;
use crate::auth::{Role, TokenGrant};
use crate::entities::tenants;
use crate::platform::identity::hex;
use crate::secrets::SecretString;

/// What tells a personal access token from a signed token.
pub const PREFIX: &str = "axp_";
/// The hexadecimal digits after the prefix: 256 random bits.
const DIGITS: usize = 64;
/// `last_used_at` is written at most this often, so a token in use is not a write at each request.
const USE_RESOLUTION: Duration = Duration::minutes(1);

pub struct NewToken<'a> {
    /// `None`: every tenant.
    pub tenant_id: Option<i32>,
    pub role: TokenRole,
    pub name: &'a str,
    pub created_by: &'a str,
    pub expires_at: DateTime<Utc>,
}

/// The tokens that a request may see and revoke.
#[derive(Debug, Clone, Copy)]
pub enum Scope<'a> {
    /// For an administrator: every token.
    All,
    /// For a user: the tokens that the user made for a tenant.
    Own { tenant_id: i32, user: &'a str },
}

fn within(scope: Scope<'_>) -> Condition {
    match scope {
        Scope::All => Condition::all(),
        Scope::Own { tenant_id, user } => Condition::all().add(Column::TenantId.eq(tenant_id)).add(Column::CreatedBy.eq(user)),
    }
}

fn sha256(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Stores a new token. The token itself is returned to be shown once: only its hash is kept.
pub async fn create(db: &impl ConnectionTrait, new: NewToken<'_>) -> Result<(Model, SecretString), DbErr> {
    let mut random = [0_u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut random);
    let token = SecretString::new(format!("{PREFIX}{}", hex(&random)));
    let row = ActiveModel {
        tenant_id: ActiveValue::Set(new.tenant_id),
        role: ActiveValue::Set(new.role),
        name: ActiveValue::Set(new.name.to_owned()),
        token_sha256: ActiveValue::Set(sha256(token.expose())),
        created_by: ActiveValue::Set(new.created_by.to_owned()),
        expires_at: ActiveValue::Set(new.expires_at),
        ..Default::default()
    };
    Ok((row.insert(db).await?, token))
}

/// The tokens of the scope, the newest first, revoked and expired ones too.
pub async fn list(db: &impl ConnectionTrait, scope: Scope<'_>, offset: u64, limit: u64) -> Result<Vec<Model>, DbErr> {
    Entity::find().filter(within(scope)).order_by_desc(Column::Id).offset(offset).limit(limit).all(db).await
}

/// Revokes a token of the scope. `false`: the scope has no such token. A token that was revoked
/// before keeps the time of its first revocation.
pub async fn revoke(db: &impl ConnectionTrait, scope: Scope<'_>, token_id: i64) -> Result<bool, DbErr> {
    let revoked = Entity::update_many().col_expr(Column::RevokedAt, Expr::cust("coalesce(revoked_at, now())")).filter(Column::Id.eq(token_id)).filter(within(scope)).exec(db).await?;
    Ok(revoked.rows_affected > 0)
}

/// What the personal access token of a request allows at `now`. `None`: it is not a token of this
/// server, or it is revoked or expired.
pub async fn verify(db: &impl ConnectionTrait, token: &str, now: DateTime<Utc>) -> Result<Option<TokenGrant>, DbErr> {
    let well_formed = token.strip_prefix(PREFIX).is_some_and(|digits| digits.len() == DIGITS && digits.bytes().all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f')));
    if !well_formed {
        return Ok(None);
    }
    let found = Entity::find().filter(Column::TokenSha256.eq(sha256(token))).filter(Column::RevokedAt.is_null()).filter(Column::ExpiresAt.gt(now)).one(db).await?;
    let Some(row) = found else {
        return Ok(None);
    };
    let tenant = match row.tenant_id {
        // A tenant takes its tokens with it when it is deleted.
        Some(id) => match tenants::Entity::find_by_id(id).one(db).await? {
            Some(tenant) => Some(tenant.name),
            None => return Ok(None),
        },
        None => None,
    };
    if row.last_used_at.is_none_or(|used| used < now - USE_RESOLUTION) {
        Entity::update_many().col_expr(Column::LastUsedAt, Expr::value(now)).filter(Column::Id.eq(row.id)).exec(db).await?;
    }
    let role = match row.role {
        TokenRole::Admin => Role::Admin,
        TokenRole::Editor => Role::Editor,
        TokenRole::Viewer => Role::Viewer,
        TokenRole::Uploader => Role::Uploader,
    };
    Ok(Some(TokenGrant { role, tenant }))
}
