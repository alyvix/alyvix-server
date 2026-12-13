// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Errors returned by the HTTP API. Their JSON bodies are part of the public contract of the
//! legacy server, so they are kept byte-compatible.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use sea_orm::DbErr;
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// An error whose body is chosen by the endpoint.
    #[error("{status}: {body}")]
    Api { status: StatusCode, body: Value },
    #[error(transparent)]
    Db(#[from] DbErr),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
    /// The token is valid, but the role or the tenants of the caller do not allow the request.
    /// The answer is the 401 of [`AppError::unauthorized`], marked with [`CallerNotAllowed`] so
    /// that `/alpha/v1` can tell it apart.
    #[error("the caller is not allowed")]
    NotAllowed,
}

/// Among the extensions of the answer of [`AppError::NotAllowed`].
#[derive(Debug, Clone, Copy)]
pub struct CallerNotAllowed;

pub type AppResult<T> = Result<T, AppError>;

pub fn legacy_error_body(name: &str, code: u16) -> Value {
    json!({"error": name, "code": code})
}

/// Reason phrase of RFC 9110, which renamed 413 and 422.
fn phrase(status: StatusCode) -> &'static str {
    match status {
        StatusCode::PAYLOAD_TOO_LARGE => "Content Too Large",
        StatusCode::UNPROCESSABLE_ENTITY => "Unprocessable Content",
        other => other.canonical_reason().unwrap_or("Error"),
    }
}

impl AppError {
    pub fn api(status: StatusCode, body: Value) -> Self {
        Self::Api { status, body }
    }

    /// `{"error": <reason phrase>, "code": <status>}`.
    pub fn http(status: StatusCode) -> Self {
        Self::api(status, legacy_error_body(phrase(status), status.as_u16()))
    }

    pub fn unauthorized() -> Self {
        Self::api(StatusCode::UNAUTHORIZED, json!({"result": "unauthorized"}))
    }

    pub fn not_found() -> Self {
        Self::http(StatusCode::NOT_FOUND)
    }

    /// 422 with a `detail` list, as for the request validation errors of the previous version.
    pub fn unprocessable(details: Vec<ValidationDetail>) -> Self {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        let mut body = legacy_error_body(phrase(status), status.as_u16());
        body["detail"] = json!(details);
        Self::api(status, body)
    }
}

/// One entry of the `detail` list of a 422 response.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ValidationDetail {
    #[serde(rename = "type")]
    pub kind: String,
    pub loc: Vec<Value>,
    pub msg: String,
    /// The rejected value (`null` when it is missing).
    pub input: Value,
    /// Parameters of the failed constraint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctx: Option<Value>,
}

impl ValidationDetail {
    pub fn new(kind: impl Into<String>, loc: Vec<Value>, msg: impl Into<String>, input: Value) -> Self {
        Self {
            kind: kind.into(),
            loc,
            msg: msg.into(),
            input,
            ctx: None,
        }
    }

    #[must_use]
    pub fn with_ctx(mut self, ctx: Value) -> Self {
        self.ctx = Some(ctx);
        self
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            Self::Api { status, body } => (status, Json(body)).into_response(),
            Self::Db(err) => {
                tracing::error!("Database error: {err}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(legacy_error_body("DbErr", 500)),
                )
                    .into_response()
            }
            Self::Internal(err) => {
                tracing::error!("Unhandled error: {err:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(legacy_error_body("InternalError", 500)),
                )
                    .into_response()
            }
            Self::NotAllowed => {
                let mut response = Self::unauthorized().into_response();
                response.extensions_mut().insert(CallerNotAllowed);
                response
            }
        }
    }
}

impl From<tokio::task::JoinError> for AppError {
    fn from(err: tokio::task::JoinError) -> Self {
        Self::Internal(anyhow::Error::new(err))
    }
}
