// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The errors of `/alpha/v1`. Every answer with a status of 400 or more has the same body
//! ([`ErrorBody`]): a stable `code` that a client may act on, a `message` that a user may read,
//! the `details` of a request that is not valid (or of the rule that it breaks), and the
//! `request_id` that support finds in the log.
//!
//! A route answers with an [`ApiError`]. The answers made before the route, by the
//! authentication, by an extractor or by the router, have the bodies of the other versions:
//! [`structured`] gives them this body, chosen by their status. The one exception is the 401 that
//! refuses a known caller for its role or its tenants ([`CallerNotAllowed`]): here it is a 403.

use std::borrow::Cow;

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sea_orm::DbErr;
use serde_json::Value;

use super::PREFIX;
use crate::alpha::schemas::ErrorBody;
use crate::api::RequestId;
use crate::error::CallerNotAllowed;

/// The largest body of an error of the other versions that is read for its `detail` list.
const LEGACY_BODY_MAX: usize = 64 * 1024;
const NOT_FOUND: &str = "Nothing was found at this address for the tenant.";
const INTERNAL: &str = "The server could not complete the request. Give the request id to support.";
const BUSY: &str = "The server is handling too many large uploads and downloads at this moment. Try again in a minute.";
const FORBIDDEN: &str = "Your role on this server, or the tenants you belong to, do not allow this request. Ask the administrator of the server.";

/// An error of a route of `/alpha/v1`.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    /// Stable: a client may act on it.
    pub code: &'static str,
    message: Cow<'static, str>,
    details: Option<Value>,
    /// What went wrong inside the server: written to the log with the request id, never sent.
    logged: Option<String>,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self { status, code, message: message.into(), details: None, logged: None }
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", NOT_FOUND)
    }

    pub fn conflict(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    /// 422: the request can be read, and what it holds breaks a rule.
    pub fn invalid(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
    }

    /// The error with `details`: what in the request breaks the rule.
    pub fn with_details(self, details: Value) -> Self {
        Self { details: Some(details), ..self }
    }

    /// 503: the request found no turn among those that take much memory.
    pub fn busy() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "server_busy", BUSY)
    }

    fn internal(logged: String) -> Self {
        Self { logged: Some(logged), ..Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", INTERNAL) }
    }

    /// The error of an answer made before the route, from its status.
    fn of_status(status: StatusCode, details: Option<Value>) -> Self {
        let (code, message) = match status {
            StatusCode::BAD_REQUEST => ("bad_request", "The request cannot be read."),
            StatusCode::UNAUTHORIZED => ("unauthorized", "The token is missing, not valid or expired. Sign in again."),
            StatusCode::NOT_FOUND => ("not_found", NOT_FOUND),
            StatusCode::METHOD_NOT_ALLOWED => ("method_not_allowed", "This address does not take this method."),
            StatusCode::PAYLOAD_TOO_LARGE => ("too_large", "The body of the request is too large."),
            StatusCode::UNPROCESSABLE_ENTITY => ("invalid_request", "The request is not valid: the details say where."),
            StatusCode::SERVICE_UNAVAILABLE => ("server_busy", BUSY),
            status if status.is_server_error() => ("internal_error", INTERNAL),
            _ => ("refused", "The request was refused."),
        };
        Self { details, ..Self::new(status, code, message) }
    }
}

impl From<DbErr> for ApiError {
    fn from(error: DbErr) -> Self {
        Self::internal(format!("Database error: {error}"))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::internal(format!("{error:#}"))
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(error: tokio::task::JoinError) -> Self {
        Self::internal(format!("A blocking task stopped: {error}"))
    }
}

/// The body is written by [`structured`], which knows the request id.
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = self.status.into_response();
        response.extensions_mut().insert(self);
        response
    }
}

/// The `detail` list of a 422 of the other versions: where the request is not valid.
async fn legacy_details(status: StatusCode, body: Body) -> Option<Value> {
    if status != StatusCode::UNPROCESSABLE_ENTITY {
        return None;
    }
    let bytes = to_bytes(body, LEGACY_BODY_MAX).await.ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?.get_mut("detail").map(Value::take)
}

/// Gives an error answer the body of `/alpha/v1`. Other answers are not touched.
async fn finish(response: Response, request_id: String) -> Response {
    if !response.status().is_client_error() && !response.status().is_server_error() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let error = match parts.extensions.remove::<ApiError>() {
        Some(error) => error,
        // The other versions answer a caller that is not allowed as one without a valid token.
        None if parts.extensions.remove::<CallerNotAllowed>().is_some() => ApiError::new(StatusCode::FORBIDDEN, "forbidden", FORBIDDEN),
        None => ApiError::of_status(parts.status, legacy_details(parts.status, body).await),
    };
    parts.status = error.status;
    if let Some(logged) = &error.logged {
        tracing::error!(request_id, "{logged}");
    }
    let body = ErrorBody { code: error.code.to_owned(), message: error.message.into_owned(), details: error.details, request_id };
    let (json, body) = Json(body).into_response().into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.extend(json.headers);
    Response::from_parts(parts, body)
}

/// The middleware that gives every error of `/alpha/v1` the same body. It runs inside the one
/// of the request context, which gives the request its id.
pub async fn structured(request: Request, next: Next) -> Response {
    let ours = request.uri().path().strip_prefix(PREFIX).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if !ours {
        return next.run(request).await;
    }
    let request_id = request.extensions().get::<RequestId>().map(|id| id.0.clone()).unwrap_or_default();
    finish(next.run(request).await, request_id).await
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use serde_json::json;

    use super::*;
    use crate::error::{AppError, ValidationDetail};

    async fn body(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        assert_eq!(response.headers().get(header::CONTENT_TYPE), Some(&HeaderValue::from_static("application/json")));
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn every_error_gets_a_code_a_safe_message_and_the_request_id() {
        let ours = finish(ApiError::conflict("name_taken", "The name is taken.").into_response(), "r1".to_owned()).await;
        assert_eq!(body(ours).await, (StatusCode::CONFLICT, json!({"code": "name_taken", "message": "The name is taken.", "request_id": "r1"})));

        // What went wrong inside is in the log only.
        let inside = finish(ApiError::from(DbErr::Custom("relation alpha.x does not exist".to_owned())).into_response(), "r2".to_owned()).await;
        let (status, inside) = body(inside).await;
        assert_eq!((status, inside["code"].as_str()), (StatusCode::INTERNAL_SERVER_ERROR, Some("internal_error")));
        assert!(!inside.to_string().contains("relation"));

        // The answers of the extractors and of the router, with the bodies of the other versions.
        let detail = ValidationDetail::new("missing", vec![json!("body"), json!("name")], "Field required", Value::Null);
        let (status, invalid) = body(finish(AppError::unprocessable(vec![detail]).into_response(), "r3".to_owned()).await).await;
        assert_eq!((status, invalid["code"].as_str(), invalid["request_id"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"), Some("r3")));
        assert_eq!(invalid["details"][0]["loc"], json!(["body", "name"]));
        let (status, unauthorized) = body(finish(AppError::unauthorized().into_response(), "r4".to_owned()).await).await;
        assert_eq!((status, unauthorized["code"].as_str(), unauthorized.get("details")), (StatusCode::UNAUTHORIZED, Some("unauthorized"), None));
        // A known caller whose role or tenants do not allow the request: 401 as before for the
        // other versions, 403 here.
        let legacy = AppError::NotAllowed.into_response();
        assert_eq!(legacy.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(to_bytes(legacy.into_body(), usize::MAX).await.unwrap(), r#"{"result":"unauthorized"}"#);
        let (status, forbidden) = body(finish(AppError::NotAllowed.into_response(), "r7".to_owned()).await).await;
        assert_eq!((status, forbidden["code"].as_str(), forbidden["message"].as_str(), forbidden["request_id"].as_str()), (StatusCode::FORBIDDEN, Some("forbidden"), Some(FORBIDDEN), Some("r7")));
        let (_, internal) = body(finish(AppError::Internal(anyhow::anyhow!("secret path C:\\x")).into_response(), "r5".to_owned()).await).await;
        assert!(internal["code"] == "internal_error" && !internal.to_string().contains("secret"));

        // The request with a large body that found no turn.
        let (status, busy) = body(finish(AppError::http(StatusCode::SERVICE_UNAVAILABLE).into_response(), "r8".to_owned()).await).await;
        assert_eq!((status, busy["code"].as_str(), busy["message"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("server_busy"), Some(BUSY)));

        // An answer that is not an error keeps its body.
        let fine = finish((StatusCode::OK, "fine").into_response(), "r6".to_owned()).await;
        assert_eq!(to_bytes(fine.into_body(), usize::MAX).await.unwrap(), "fine");
    }
}
