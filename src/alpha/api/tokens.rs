// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/super-admin/tokens` and `/{tenant_name}/tokens`: personal access tokens.
//!
//! An administrator makes, lists and revokes the tokens of everybody. A user makes tokens for a
//! tenant with a role that is not above the user's own, and sees and revokes only those. A token
//! is shown once, in the answer that makes it. Only a user who signed in manages tokens: a
//! request that comes with a personal access token cannot make another one, so a token that
//! leaked cannot outlive its expiry.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use sea_orm::ConnectionTrait;
use serde::Deserialize;

use super::error::{ApiError, ApiResult};
use super::runners::check_tenant;
use crate::alpha::entities::enums::TokenRole;
use crate::alpha::repositories::tokens::{self, NewToken, Scope};
use crate::alpha::schemas::{ErrorBody, OwnTokenCreate, Paging, ShortText, TokenCreate, TokenCreated, TokenDays, TokenPage};
use crate::api::extract::{Caller, Read, RequireAdmin, Tenant, ValidJson, ValidPath, ValidQuery};
use crate::auth::{Principal, Role};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct TokenPath {
    token_id: i64,
}

const USER_REQUIRED: &str = "Personal access tokens are managed by a user who signed in, and the token of this request names no user.";
const ADMIN_OF_ONE_TENANT: &str = "A token with the role admin is for every tenant: its tenant_id must be null.";
const ADMIN_IN_TENANT: &str = "A token with the role admin is made by an administrator, for every tenant.";
const ROLE_ABOVE: &str = "A viewer makes tokens with the role viewer only.";

/// The name of the user of the request. A personal access token has none.
fn user(principal: &Principal) -> ApiResult<&str> {
    principal.user().ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "user_required", USER_REQUIRED))
}

fn role_refused(message: &'static str) -> ApiError {
    ApiError::invalid("role_not_allowed", message)
}

async fn create(db: &impl ConnectionTrait, user: &str, tenant_id: Option<i32>, name: &ShortText, role: TokenRole, days: TokenDays, now: DateTime<Utc>) -> ApiResult<TokenCreated> {
    let new = NewToken { tenant_id, role, name: name.as_str(), created_by: user, expires_at: now + Duration::days(days.get()) };
    let (row, token) = tokens::create(db, new).await?;
    Ok(TokenCreated { info: row.into(), token: token.expose().to_owned() })
}

async fn create_any(db: &impl ConnectionTrait, user: &str, body: &TokenCreate, now: DateTime<Utc>) -> ApiResult<TokenCreated> {
    if body.role == TokenRole::Admin && body.tenant_id.is_some() {
        return Err(role_refused(ADMIN_OF_ONE_TENANT));
    }
    if let Some(tenant_id) = body.tenant_id {
        check_tenant(db, tenant_id).await?;
    }
    create(db, user, body.tenant_id, &body.name, body.role, body.expires_in_days, now).await
}

/// A token of the user for the tenant. `may_edit`: the user is an editor of the tenant or an
/// administrator; otherwise a viewer.
async fn create_own(db: &impl ConnectionTrait, user: &str, tenant_id: i32, may_edit: bool, body: &OwnTokenCreate, now: DateTime<Utc>) -> ApiResult<TokenCreated> {
    match body.role {
        TokenRole::Admin => return Err(role_refused(ADMIN_IN_TENANT)),
        TokenRole::Editor | TokenRole::Uploader if !may_edit => return Err(role_refused(ROLE_ABOVE)),
        TokenRole::Editor | TokenRole::Uploader | TokenRole::Viewer => {}
    }
    create(db, user, Some(tenant_id), &body.name, body.role, body.expires_in_days, now).await
}

async fn list(db: &impl ConnectionTrait, scope: Scope<'_>, paging: &Paging) -> ApiResult<TokenPage> {
    let (rows, next_offset) = paging.cut(tokens::list(db, scope, paging.offset(), paging.rows()).await?);
    Ok(TokenPage { tokens: rows.into_iter().map(Into::into).collect(), next_offset })
}

async fn revoke(db: &impl ConnectionTrait, scope: Scope<'_>, token_id: i64) -> ApiResult<StatusCode> {
    if tokens::revoke(db, scope, token_id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::not_found()) }
}

#[utoipa::path(
    get, path = "/super-admin/tokens", tag = "tokens", summary = "List the personal access tokens of everybody, the newest first",
    params(Paging),
    responses((status = 200, body = TokenPage), (status = 401, body = ErrorBody), (status = 403, description = "The role or the tenants of the caller do not allow the request (`forbidden`), or the request came with a personal access token (`user_required`)", body = ErrorBody))
)]
pub async fn list_tokens(_: RequireAdmin, Caller(principal): Caller, ValidQuery(paging): ValidQuery<Paging>, State(state): State<AppState>) -> ApiResult<Json<TokenPage>> {
    user(&principal)?;
    Ok(Json(list(&state.db, Scope::All, &paging).await?))
}

#[utoipa::path(
    post, path = "/super-admin/tokens", tag = "tokens", summary = "Make a personal access token with any role, for one tenant or for all",
    description = "The answer shows the token once: the server keeps only its hash.",
    request_body = TokenCreate,
    responses(
        (status = 201, body = TokenCreated), (status = 401, body = ErrorBody),
        (status = 403, description = "The role or the tenants of the caller do not allow the request (`forbidden`), or the request came with a personal access token (`user_required`)", body = ErrorBody),
        (status = 422, description = "The body is not valid, no tenant has the id (`tenant_unknown`), or the role admin with a tenant (`role_not_allowed`)", body = ErrorBody)
    )
)]
pub async fn create_token(_: RequireAdmin, Caller(principal): Caller, State(state): State<AppState>, ValidJson(body): ValidJson<TokenCreate>) -> ApiResult<(StatusCode, Json<TokenCreated>)> {
    let created = create_any(&state.db, user(&principal)?, &body, Utc::now()).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

#[utoipa::path(
    delete, path = "/super-admin/tokens/{token_id}", tag = "tokens", summary = "Revoke a personal access token",
    params(("token_id" = i64, Path)),
    responses((status = 204, description = "The token is revoked"), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn revoke_token(_: RequireAdmin, Caller(principal): Caller, ValidPath(path): ValidPath<TokenPath>, State(state): State<AppState>) -> ApiResult<StatusCode> {
    user(&principal)?;
    revoke(&state.db, Scope::All, path.token_id).await
}

#[utoipa::path(
    get, path = "/{tenant_name}/tokens", tag = "tokens", summary = "List the personal access tokens that the user made for the tenant",
    params(("tenant_name" = String, Path), Paging),
    responses((status = 200, body = TokenPage), (status = 401, body = ErrorBody), (status = 403, description = "The role or the tenants of the caller do not allow the request (`forbidden`), or the request came with a personal access token (`user_required`)", body = ErrorBody))
)]
pub async fn list_own_tokens(scope: Tenant<Read>, Caller(principal): Caller, ValidQuery(paging): ValidQuery<Paging>, State(state): State<AppState>) -> ApiResult<Json<TokenPage>> {
    let own = Scope::Own { tenant_id: scope.tenant.id, user: user(&principal)? };
    Ok(Json(list(&state.db, own, &paging).await?))
}

#[utoipa::path(
    post, path = "/{tenant_name}/tokens", tag = "tokens", summary = "Make a personal access token of the user for the tenant",
    description = "An editor makes tokens with the role editor, viewer or uploader; a viewer, with the role viewer. The answer shows the token once.",
    params(("tenant_name" = String, Path)),
    request_body = OwnTokenCreate,
    responses(
        (status = 201, body = TokenCreated), (status = 401, body = ErrorBody),
        (status = 403, description = "The role or the tenants of the caller do not allow the request (`forbidden`), or the request came with a personal access token (`user_required`)", body = ErrorBody),
        (status = 422, description = "The body is not valid, or the role is above the one of the user (`role_not_allowed`)", body = ErrorBody)
    )
)]
pub async fn create_own_token(scope: Tenant<Read>, Caller(principal): Caller, State(state): State<AppState>, ValidJson(body): ValidJson<OwnTokenCreate>) -> ApiResult<(StatusCode, Json<TokenCreated>)> {
    let may_edit = principal.has_role(Role::Admin).map_err(anyhow::Error::from)? || principal.has_role(Role::Editor).map_err(anyhow::Error::from)?;
    let created = create_own(&state.db, user(&principal)?, scope.tenant.id, may_edit, &body, Utc::now()).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

#[utoipa::path(
    delete, path = "/{tenant_name}/tokens/{token_id}", tag = "tokens", summary = "Revoke a personal access token that the user made for the tenant",
    params(("tenant_name" = String, Path), ("token_id" = i64, Path)),
    responses((status = 204, description = "The token is revoked"), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn revoke_own_token(scope: Tenant<Read>, Caller(principal): Caller, ValidPath(path): ValidPath<TokenPath>, State(state): State<AppState>) -> ApiResult<StatusCode> {
    let own = Scope::Own { tenant_id: scope.tenant.id, user: user(&principal)? };
    revoke(&state.db, own, path.token_id).await
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait, ActiveValue, EntityTrait};
    use serde_json::json;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::access_tokens;
    use crate::auth::TokenGrant;
    use crate::entities::tenants;

    fn page() -> Paging {
        serde_json::from_value(json!({})).unwrap()
    }

    fn refused<T: std::fmt::Debug>(result: ApiResult<T>) -> (StatusCode, &'static str) {
        let error = result.expect_err("refused");
        (error.status, error.code)
    }

    fn any(role: &str, tenant_id: Option<i32>) -> TokenCreate {
        serde_json::from_value(json!({"name": "pipeline", "role": role, "tenant_id": tenant_id})).unwrap()
    }

    fn own(role: &str) -> OwnTokenCreate {
        serde_json::from_value(json!({"name": "my laptop", "role": role, "expires_in_days": 7})).unwrap()
    }

    #[test]
    fn only_a_user_who_signed_in_manages_tokens() {
        let signed = Principal::Claims { claims: json!({"user": "anna"}), mapping: None };
        assert_eq!(user(&signed).unwrap(), "anna");
        let token = Principal::Token(TokenGrant { role: Role::Admin, tenant: None });
        assert_eq!(refused(user(&token)), (StatusCode::FORBIDDEN, "user_required"));
        assert_eq!(refused(user(&Principal::Claims { claims: json!({}), mapping: None })), (StatusCode::FORBIDDEN, "user_required"));
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_token_is_shown_once_and_allows_its_role_in_its_tenant_until_it_expires_or_is_revoked() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let mut ids = Vec::new();
        for name in ["ours", "others"] {
            ids.push(tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id);
        }
        let (ours, others) = (ids[0], ids[1]);
        // In microseconds, as the database keeps a time.
        let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
        let granted =|token: String, at: DateTime<Utc>| async move { tokens::verify(db, &token, at).await.unwrap() };

        // An administrator makes a token of every role; the role admin only for every tenant.
        assert_eq!(refused(create_any(db, "root", &any("admin", Some(ours)), now).await), (StatusCode::UNPROCESSABLE_ENTITY, "role_not_allowed"));
        assert_eq!(refused(create_any(db, "root", &any("viewer", Some(i32::MAX)), now).await), (StatusCode::UNPROCESSABLE_ENTITY, "tenant_unknown"));
        let admin = create_any(db, "root", &any("admin", None), now).await.unwrap();
        assert_eq!(granted(admin.token.clone(), now).await, Some(TokenGrant { role: Role::Admin, tenant: None }));
        let uploader = create_any(db, "root", &any("uploader", Some(ours)), now).await.unwrap();
        assert_eq!(granted(uploader.token.clone(), now).await, Some(TokenGrant { role: Role::Uploader, tenant: Some("ours".to_owned()) }));
        // The default life is 90 days; only the hash of the token is stored.
        assert_eq!((uploader.info.expires_at, uploader.info.created_by.as_str(), uploader.info.tenant_id), (now + Duration::days(90), "root", Some(ours)));
        let row = access_tokens::Entity::find_by_id(uploader.info.id).one(db).await.unwrap().unwrap();
        assert!(uploader.token.starts_with("axp_") && uploader.token.len() == 68 && !row.token_sha256.is_empty() && row.token_sha256 != uploader.token.as_bytes());
        assert!(row.last_used_at.is_some());

        // What is not a token of this server allows nothing.
        let mut changed = uploader.token.clone();
        changed.replace_range(67.., if changed.ends_with('0') { "1" } else { "0" });
        for wrong in [changed, uploader.token.to_uppercase(), uploader.token[4..].to_owned(), format!("{}0", uploader.token), "axp_".to_owned(), String::new()] {
            assert_eq!(granted(wrong.clone(), now).await, None, "{wrong}");
        }
        // After its expiry, and after its revocation.
        assert!(granted(uploader.token.clone(), now + Duration::days(90) - Duration::seconds(1)).await.is_some());
        assert_eq!(granted(uploader.token.clone(), now + Duration::days(90)).await, None);
        assert_eq!(revoke(db, Scope::All, uploader.info.id).await.unwrap(), StatusCode::NO_CONTENT);
        assert_eq!(granted(uploader.token.clone(), now).await, None);
        let first = access_tokens::Entity::find_by_id(uploader.info.id).one(db).await.unwrap().unwrap().revoked_at;
        assert_eq!(revoke(db, Scope::All, uploader.info.id).await.unwrap(), StatusCode::NO_CONTENT);
        assert_eq!(access_tokens::Entity::find_by_id(uploader.info.id).one(db).await.unwrap().unwrap().revoked_at, first);
        assert_eq!(refused(revoke(db, Scope::All, i64::MAX).await), (StatusCode::NOT_FOUND, "not_found"));

        // A user makes tokens for a tenant, not above the user's role.
        assert_eq!(refused(create_own(db, "anna", ours, true, &own("admin"), now).await), (StatusCode::UNPROCESSABLE_ENTITY, "role_not_allowed"));
        for role in ["editor", "uploader"] {
            assert_eq!(refused(create_own(db, "vera", ours, false, &own(role), now).await), (StatusCode::UNPROCESSABLE_ENTITY, "role_not_allowed"), "{role}");
        }
        let viewer = create_own(db, "vera", ours, false, &own("viewer"), now).await.unwrap();
        let editor = create_own(db, "anna", ours, true, &own("editor"), now).await.unwrap();
        assert_eq!((editor.info.expires_at, editor.info.name.as_str()), (now + Duration::days(7), "my laptop"));
        assert_eq!(granted(editor.token.clone(), now).await, Some(TokenGrant { role: Role::Editor, tenant: Some("ours".to_owned()) }));
        let elsewhere = create_own(db, "anna", others, true, &own("viewer"), now).await.unwrap();

        // A user sees and revokes only the own tokens of the tenant; an administrator, all.
        let ids_of = |page: TokenPage| page.tokens.into_iter().map(|token| token.id).collect::<Vec<i64>>();
        let annas = Scope::Own { tenant_id: ours, user: "anna" };
        assert_eq!(ids_of(list(db, annas, &page()).await.unwrap()), [editor.info.id]);
        assert_eq!(ids_of(list(db, Scope::Own { tenant_id: others, user: "anna" }, &page()).await.unwrap()), [elsewhere.info.id]);
        assert_eq!(ids_of(list(db, Scope::All, &page()).await.unwrap()), [elsewhere.info.id, editor.info.id, viewer.info.id, uploader.info.id, admin.info.id]);
        for not_hers in [viewer.info.id, elsewhere.info.id, admin.info.id] {
            assert_eq!(refused(revoke(db, annas, not_hers).await), (StatusCode::NOT_FOUND, "not_found"));
        }
        assert!(granted(viewer.token.clone(), now).await.is_some());
        assert_eq!(revoke(db, annas, editor.info.id).await.unwrap(), StatusCode::NO_CONTENT);
        assert_eq!(granted(editor.token.clone(), now).await, None);

        // The tokens of a tenant go with it.
        tenants::Entity::delete_by_id(others).exec(db).await.unwrap();
        assert_eq!(granted(elsewhere.token.clone(), now).await, None);
        database.drop().await;
    }
}
