// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Request extractors. Invalid input is answered with 422 and a `detail` list, the way the
//! previous version reported its validation errors.

use std::marker::PhantomData;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{FromRequest, FromRequestParts, Path, RawPathParams, Request};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::auth::{self, Principal, TenantAccess};
use crate::entities::tenants;
use crate::error::{AppError, ValidationDetail};
use crate::repositories;
use crate::schemas::lax::KIND_SEPARATOR;
use crate::state::AppState;

const INT_PARSING_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";

fn path_to_loc(root: &str, path: &serde_path_to_error::Path) -> Vec<Value> {
    use serde_path_to_error::Segment;
    let mut loc = vec![json!(root)];
    for segment in path.iter() {
        match segment {
            Segment::Seq { index } => loc.push(json!(index)),
            Segment::Map { key } => loc.push(json!(key)),
            Segment::Enum { variant } => loc.push(json!(variant)),
            Segment::Unknown => {}
        }
    }
    loc
}

/// The value found at `loc` (its first item is the root name) in `source`.
fn input_at(source: &Value, loc: &[Value]) -> Value {
    loc.iter()
        .skip(1)
        .try_fold(source, |value, key| match key {
            Value::String(name) => value.get(name.as_str()),
            Value::Number(index) => index
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| value.get(index)),
            _ => None,
        })
        .cloned()
        .unwrap_or(Value::Null)
}

/// Error type and message for a serde "invalid type" error, named as the previous version did.
fn invalid_type(message: &str, at_root: bool) -> Option<(&'static str, &'static str)> {
    let expected = message.strip_prefix("invalid type: ")?.split(", expected ").nth(1)?;
    let is_integer = expected
        .strip_prefix(['i', 'u'])
        .is_some_and(|bits| bits.parse::<u8>().is_ok());
    Some(if expected.contains("sequence") {
        ("list_type", "Input should be a valid list")
    } else if (expected.contains("map") || expected.starts_with("struct")) && at_root {
        (
            "model_attributes_type",
            "Input should be a valid dictionary or object to extract fields from",
        )
    } else if expected.contains("map") || expected.starts_with("struct") {
        ("dict_type", "Input should be a valid dictionary")
    } else if is_integer || expected.contains("integer") {
        ("int_type", "Input should be a valid integer")
    } else if expected.contains("string") {
        ("string_type", "Input should be a valid string")
    } else if expected.contains("boolean") {
        ("bool_type", "Input should be a valid boolean")
    } else {
        return None;
    })
}

/// Turn a deserialization error into a validation detail located under `root`; `source` is the
/// whole input, used to report the rejected value.
fn validation_detail<E: std::fmt::Display>(
    root: &str,
    err: &serde_path_to_error::Error<E>,
    source: &Value,
) -> ValidationDetail {
    let mut loc = path_to_loc(root, err.path());
    let message = err.inner().to_string();
    if let Some(field) = message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split('`').next())
    {
        loc.push(json!(field));
        return ValidationDetail::new("missing", loc, "Field required", Value::Null);
    }
    let input = input_at(source, &loc);
    if let Some((kind, text)) = message.split_once(KIND_SEPARATOR) {
        return ValidationDetail::new(kind, loc, text, input);
    }
    if let Some((kind, text)) = invalid_type(&message, loc.len() == 1) {
        return ValidationDetail::new(kind, loc, text, input);
    }
    if message.contains("invalid digit") || message.contains("number too") {
        return ValidationDetail::new("int_parsing", loc, INT_PARSING_MESSAGE, input);
    }
    ValidationDetail::new("value_error", loc, message, input)
}

/// Query string or form fields as a JSON object (the first value wins), to report the rejected values.
fn pairs_to_value(encoded: &[u8]) -> Value {
    let mut fields = Map::new();
    for (key, value) in form_urlencoded::parse(encoded) {
        fields.entry(key.into_owned()).or_insert_with(|| Value::String(value.into_owned()));
    }
    Value::Object(fields)
}

/// Position of a JSON syntax error as a character offset, the way the previous version reported it.
fn char_offset(body: &[u8], line: usize, column: usize) -> usize {
    let text = String::from_utf8_lossy(body);
    let preceding: usize = text
        .split_inclusive('\n')
        .take(line.saturating_sub(1))
        .map(|line| line.chars().count())
        .sum();
    preceding + column.saturating_sub(1)
}

async fn read_body<S: Send + Sync>(req: Request, state: &S) -> Result<Bytes, AppError> {
    Bytes::from_request(req, state).await.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            AppError::http(StatusCode::PAYLOAD_TOO_LARGE)
        } else {
            AppError::http(StatusCode::BAD_REQUEST)
        }
    })
}

/// A missing `Content-Type` is read as JSON too, as the previous versions did.
fn has_json_content_type(req: &Request) -> bool {
    req.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| {
            let mime = value.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
            mime.strip_prefix("application/")
                .is_some_and(|subtype| subtype == "json" || subtype.ends_with("+json"))
        })
}

/// The JSON body of the request; a body of another type is rejected as not being an object.
async fn json_body<S: Send + Sync>(req: Request, state: &S) -> Result<Value, AppError> {
    let is_json = has_json_content_type(&req);
    let body = read_body(req, state).await?;
    if !is_json && !body.is_empty() {
        return Err(AppError::unprocessable(vec![ValidationDetail::new(
            "model_attributes_type",
            vec![json!("body")],
            "Input should be a valid dictionary or object to extract fields from",
            json!(String::from_utf8_lossy(&body)),
        )]));
    }
    parse_json(&body)
}

fn parse_json(body: &[u8]) -> Result<Value, AppError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(AppError::unprocessable(vec![ValidationDetail::new(
            "missing",
            vec![json!("body")],
            "Field required",
            Value::Null,
        )]));
    }
    serde_json::from_slice(body).map_err(|err| {
        let message = err.to_string();
        let reason = message.rsplit_once(" at line ").map_or(message.as_str(), |(reason, _)| reason);
        AppError::unprocessable(vec![
            ValidationDetail::new(
                "json_invalid",
                vec![json!("body"), json!(char_offset(body, err.line(), err.column()))],
                "JSON decode error",
                json!({}),
            )
            .with_ctx(json!({"error": reason})),
        ])
    })
}

fn deserialize_body<T: DeserializeOwned>(value: Value) -> Result<T, AppError> {
    serde_path_to_error::deserialize(&value)
        .map_err(|err| AppError::unprocessable(vec![validation_detail("body", &err, &value)]))
}

pub struct ValidJson<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for ValidJson<T> {
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        deserialize_body(json_body(req, state).await?).map(Self)
    }
}

/// JSON body of a creation: `null`, `""` and `"null"` values are dropped, so that the column
/// default is used.
pub struct CreateJson<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for CreateJson<T> {
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let mut value = json_body(req, state).await?;
        if let Value::Object(map) = &mut value {
            map.retain(|_, item| !matches!(item, Value::Null) && item != "" && item != "null");
        }
        deserialize_body(value).map(Self)
    }
}

pub struct ValidQuery<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for ValidQuery<T> {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let query = parts.uri.query().unwrap_or_default();
        let deserializer = serde_urlencoded::Deserializer::new(form_urlencoded::parse(query.as_bytes()));
        serde_path_to_error::deserialize(deserializer).map(Self).map_err(|err| {
            AppError::unprocessable(vec![validation_detail(
                "query",
                &err,
                &pairs_to_value(query.as_bytes()),
            )])
        })
    }
}

pub struct ValidPath<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for ValidPath<T> {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Path::<T>::from_request_parts(parts, state)
            .await
            .map(|Path(value)| Self(value))
            .map_err(path_rejection)
    }
}

fn path_rejection(rejection: PathRejection) -> AppError {
    use axum::extract::path::ErrorKind;
    match rejection {
        PathRejection::FailedToDeserializePathParams(err) => {
            let detail = match err.kind() {
                ErrorKind::ParseErrorAtKey { key, value, .. } => ValidationDetail::new(
                    "int_parsing",
                    vec![json!("path"), json!(key)],
                    INT_PARSING_MESSAGE,
                    json!(value),
                ),
                other => ValidationDetail::new("value_error", vec![json!("path")], other.to_string(), Value::Null),
            };
            AppError::unprocessable(vec![detail])
        }
        other => AppError::Internal(anyhow::anyhow!("path parameters: {other}")),
    }
}

/// The authenticated caller, resolved by the authentication middleware.
pub struct Caller(pub Arc<Principal>);

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Arc<Principal>>()
            .map(|principal| Self(Arc::clone(principal)))
            .ok_or_else(AppError::unauthorized)
    }
}

pub struct RequireAdmin;

impl<S: Send + Sync> FromRequestParts<S> for RequireAdmin {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Caller(principal) = Caller::from_request_parts(parts, state).await?;
        auth::authorize_admin(&principal)?;
        Ok(Self)
    }
}

pub struct RequireAnyRole;

impl<S: Send + Sync> FromRequestParts<S> for RequireAnyRole {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Caller(principal) = Caller::from_request_parts(parts, state).await?;
        auth::authorize_any_role(&principal)?;
        Ok(Self)
    }
}

/// The `{tenant_name}` segment of the route.
async fn tenant_name(parts: &mut Parts, state: &AppState) -> Result<String, AppError> {
    let params = RawPathParams::from_request_parts(parts, state)
        .await
        .map_err(|err| AppError::Internal(anyhow::anyhow!("path parameters: {err}")))?;
    params
        .iter()
        .find(|(key, _)| *key == "tenant_name")
        .map(|(_, value)| value.to_owned())
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("the route has no tenant_name")))
}

async fn load_tenant(state: &AppState, name: &str) -> Result<tenants::Model, AppError> {
    repositories::tenants::by_name(&state.db, name)
        .await?
        .ok_or(AppError::NotAllowed)
}

pub trait AccessLevel {
    const ACCESS: TenantAccess;
}

pub struct Read;
pub struct Write;
pub struct TagsRead;
pub struct SessionUpdate;
pub struct Upload;

impl AccessLevel for Read {
    const ACCESS: TenantAccess = TenantAccess::Read;
}
impl AccessLevel for Write {
    const ACCESS: TenantAccess = TenantAccess::Write;
}
impl AccessLevel for TagsRead {
    const ACCESS: TenantAccess = TenantAccess::TagsRead;
}
impl AccessLevel for SessionUpdate {
    const ACCESS: TenantAccess = TenantAccess::SessionUpdate;
}
impl AccessLevel for Upload {
    const ACCESS: TenantAccess = TenantAccess::Upload;
}

/// The tenant of the route, once `A` access is authorized; an unknown tenant is refused as one
/// that the caller may not use.
pub struct Tenant<A> {
    pub tenant: tenants::Model,
    access: PhantomData<A>,
}

impl<A: AccessLevel> FromRequestParts<AppState> for Tenant<A> {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let Caller(principal) = Caller::from_request_parts(parts, state).await?;
        let name = tenant_name(parts, state).await?;
        auth::authorize_tenant(&principal, &name, A::ACCESS)?;
        Ok(Self {
            tenant: load_tenant(state, &name).await?,
            access: PhantomData,
        })
    }
}

/// The tenant of the route, for the endpoints reserved to the admin.
pub struct AdminTenant(pub tenants::Model);

impl FromRequestParts<AppState> for AdminTenant {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        RequireAdmin::from_request_parts(parts, state).await?;
        let name = tenant_name(parts, state).await?;
        load_tenant(state, &name).await.map(Self)
    }
}
