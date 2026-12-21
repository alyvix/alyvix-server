// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! CORS, request id and access log, `OPTIONS` answers, deprecated API versions and authentication.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::{Body, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde_json::json;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::alpha::api::PREFIX as ALPHA_PREFIX;
use crate::alpha::repositories::tokens;
use crate::auth::Principal;
use crate::error::AppError;
use crate::state::AppState;
use crate::version::API_DEPRECATED;

const REQUEST_ID_HEADER: &str = "x-request-id";
/// A body over this size, or of a size that the request does not state, is a large one.
const LARGE_BODY: u64 = 1024 * 1024;
/// How many large bodies the server reads at once. A body is held whole in memory, up to the
/// limit of its route, so without this a few callers could take all the memory of the server.
static LARGE_BODIES: Semaphore = Semaphore::const_new(8);
/// How long a request waits for its turn before the answer is 503.
pub const TURN_WAIT: Duration = Duration::from_secs(30);
/// What the 503 says in `Retry-After`, in seconds.
const TURN_RETRY_AFTER: &str = "30";

/// Every method is allowed; the list is sent back to the preflight requests.
const CORS_METHODS: [&str; 8] = ["DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "QUERY"];
/// The CORS-safelisted headers plus `Authorization`, lowercase and sorted.
const CORS_HEADERS: [&str; 5] = [
    "accept",
    "accept-language",
    "authorization",
    "content-language",
    "content-type",
];
const CORS_ALLOW_METHODS: &str = "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY";
const CORS_ALLOW_HEADERS: &str = "Accept, Accept-Language, Authorization, Content-Language, Content-Type";
const CORS_MAX_AGE: &str = "600";
const CORS_PREFLIGHT_VARY: &str =
    "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network";
const REQUEST_PRIVATE_NETWORK: &str = "access-control-request-private-network";

/// Answer a CORS preflight: any origin is allowed and echoed back, since credentials are allowed.
/// Private network access is not allowed.
fn cors_preflight(request: &Request, origin: HeaderValue) -> Response {
    let headers = request.headers();
    let method_allowed = headers
        .get(header::ACCESS_CONTROL_REQUEST_METHOD)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|method| CORS_METHODS.contains(&method));
    let headers_allowed = headers
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .is_none_or(|value| {
            value.to_str().is_ok_and(|requested| {
                requested
                    .split(',')
                    .all(|name| CORS_HEADERS.contains(&name.trim().to_ascii_lowercase().as_str()))
            })
        });
    let failures: Vec<&str> = [
        (!method_allowed).then_some("method"),
        (!headers_allowed).then_some("headers"),
        headers.contains_key(REQUEST_PRIVATE_NETWORK).then_some("private-network"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let (status, body) = if failures.is_empty() {
        (StatusCode::OK, "OK".to_owned())
    } else {
        (StatusCode::BAD_REQUEST, format!("Disallowed CORS {}", failures.join(", ")))
    };
    let mut response = (status, body).into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(header::VARY, HeaderValue::from_static(CORS_PREFLIGHT_VARY));
    response_headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(CORS_ALLOW_METHODS),
    );
    response_headers.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static(CORS_MAX_AGE));
    response_headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(CORS_ALLOW_HEADERS),
    );
    response_headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    response_headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    response
}

/// Add `Origin` to the `Vary` header, merging the values already present.
fn vary_on_origin(headers: &mut HeaderMap) {
    let mut values: Vec<&str> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    values.push("Origin");
    if let Ok(value) = HeaderValue::from_str(&values.join(", ")) {
        headers.insert(header::VARY, value);
    }
}

/// CORS for any origin with credentials: the origin is echoed back. Only an `OPTIONS` request
/// with `Origin` and `Access-Control-Request-Method` is a preflight.
pub async fn cors(request: Request, next: Next) -> Response {
    let mut origin = request.headers().get(header::ORIGIN).cloned();
    if request.method() == Method::OPTIONS
        && request.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
        && let Some(origin) = origin.take()
    {
        return cors_preflight(&request, origin);
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if let Some(origin) = origin {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    vary_on_origin(headers);
    response
}

/// The turn of a request among those that take much memory, or nothing when the wait is over.
/// The turn ends when the answer drops it.
pub async fn turn(queue: &'static Semaphore, wait: Duration) -> Option<SemaphorePermit<'static>> {
    tokio::time::timeout(wait, queue.acquire()).await.ok()?.ok()
}

fn is_large(body: &Body) -> bool {
    body.size_hint().upper().is_none_or(|size| size > LARGE_BODY)
}

/// Lets only a few requests with a large body through at once; the others wait for a turn, and
/// get a 503 with `Retry-After` when none comes. It runs after the authentication, so only a
/// known caller takes a turn.
pub async fn large_bodies(request: Request, next: Next) -> Response {
    if !is_large(request.body()) {
        return next.run(request).await;
    }
    match turn(&LARGE_BODIES, TURN_WAIT).await {
        Some(_turn) => next.run(request).await,
        None => {
            let mut response = AppError::http(StatusCode::SERVICE_UNAVAILABLE).into_response();
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static(TURN_RETRY_AFTER));
            response
        }
    }
}

/// The id of a request, also sent in the header `x-request-id`. The middleware of the request
/// context puts it among the extensions of the request, for the errors that show it.
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

pub async fn request_context(mut request: Request, next: Next) -> Response {
    let request_id = uuid::Uuid::new_v4().simple().to_string();
    request.extensions_mut().insert(RequestId(request_id.clone()));
    let started = Instant::now();
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let mut response = next.run(request).await;
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    tracing::debug!(
        target: "alyvix_server::access",
        request_id,
        class_name = "RequestContextMiddleware",
        "{method} {path} -> {} ({:.1} ms)",
        response.status().as_u16(),
        started.elapsed().as_secs_f64() * 1000.0
    );
    response
}

/// Answer every `OPTIONS` request that is not a CORS preflight with `{"SUCCESS": true}`, as the
/// previous versions. The preflight requests are answered by the CORS middleware before.
pub async fn options(request: Request, next: Next) -> Response {
    if request.method() == Method::OPTIONS {
        return Json(json!({"SUCCESS": true})).into_response();
    }
    next.run(request).await
}

fn is_deprecated(path: &str) -> bool {
    path.strip_prefix('/')
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|version| API_DEPRECATED.contains(&version))
}

/// Reject the API versions that are no longer served.
pub async fn deprecated_versions(request: Request, next: Next) -> Response {
    if is_deprecated(request.uri().path()) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"result": "API VERSION DEPRECATED"})),
        )
            .into_response();
    }
    next.run(request).await
}

fn is_public(method: &Method, path: &str) -> bool {
    method == Method::OPTIONS
        || path.starts_with("/v6/apidocs")
        || path == "/v6/openapi.json"
        || path.starts_with("/static/")
        // A client must learn how to sign in before it has a token.
        || (method == Method::GET && path.strip_prefix(ALPHA_PREFIX) == Some("/sign-in"))
}

/// A route of the new API, with its switch on. Only these routes take a personal access token
/// or a token of the second issuer: the other versions keep their one way in, the signed token
/// of the key file.
fn in_new_api(alpha_enabled: bool, path: &str) -> bool {
    alpha_enabled && path.strip_prefix(ALPHA_PREFIX).is_some_and(|rest| rest.starts_with('/'))
}

/// Authenticate every request before routing; the authorization policies are applied by the
/// extractors of the routes. Every request needs a valid token, whatever its source address.
pub async fn authenticate(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    if is_public(request.method(), request.uri().path()) {
        return next.run(request).await;
    }
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    // What the new API takes besides the signed token of the key file.
    let bearer = authorization
        .and_then(|value| value.split(' ').nth(1))
        .filter(|_| in_new_api(state.settings.alpha.enabled, request.uri().path()));
    let principal = match bearer.filter(|token| token.starts_with(tokens::PREFIX)) {
        Some(token) => match tokens::verify(&state.db, token, Utc::now()).await {
            Ok(Some(grant)) => Principal::Token(grant),
            Ok(None) => return AppError::unauthorized().into_response(),
            Err(err) => return AppError::from(err).into_response(),
        },
        None => match (state.jwt.verify(authorization), bearer.zip(state.identity_provider.as_ref())) {
            (Ok(claims), _) => Principal::Claims {
                claims,
                mapping: state.role_mapping.clone(),
            },
            (Err(_), Some((token, provider))) => match provider.verify(token).await {
                Some(claims) => Principal::Claims {
                    claims,
                    mapping: Some(provider.mapping.clone()),
                },
                None => return AppError::unauthorized().into_response(),
            },
            (Err(err), None) => return err.into_response(),
        },
    };
    request.extensions_mut().insert(Arc::new(principal));
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::{Body, Bytes};
    use axum::http::Method;
    use tokio::sync::Semaphore;

    use super::{LARGE_BODY, in_new_api, is_deprecated, is_large, is_public, turn};

    #[test]
    fn a_body_is_large_over_the_size_or_when_its_size_is_not_stated() {
        let size = usize::try_from(LARGE_BODY).unwrap();
        assert!(!is_large(&Body::empty()));
        assert!(!is_large(&Body::from(vec![0_u8; size])));
        assert!(is_large(&Body::from(vec![0_u8; size + 1])));
        assert!(is_large(&Body::from_stream(futures_util::stream::empty::<std::io::Result<Bytes>>())));
    }

    #[tokio::test]
    async fn a_request_waits_for_its_turn_and_gives_up_when_none_comes() {
        static QUEUE: Semaphore = Semaphore::const_new(1);
        let wait = Duration::from_millis(50);
        let first = turn(&QUEUE, wait).await;
        assert!(first.is_some());
        assert!(turn(&QUEUE, wait).await.is_none());
        drop(first);
        assert!(turn(&QUEUE, wait).await.is_some());
    }

    #[test]
    fn only_the_way_to_sign_in_of_the_new_api_takes_no_token() {
        assert!(is_public(&Method::GET, "/alpha/v1/sign-in"));
        assert!(is_public(&Method::GET, "/v6/openapi.json"));
        // A name at the end of a path opens nothing.
        assert!(!is_public(&Method::PUT, "/alpha/v1/ours/files/openapi.json"));
        for (method, path) in [(Method::POST, "/alpha/v1/sign-in"), (Method::GET, "/alpha/v1/sign-in/x"), (Method::GET, "/alpha/v1/ours/sign-in"), (Method::GET, "/v6/sign-in"), (Method::GET, "/alpha/v1/server")] {
            assert!(!is_public(&method, path), "{method} {path}");
        }
    }

    #[test]
    fn only_the_new_api_takes_a_personal_access_token_or_a_token_of_the_second_issuer() {
        assert!(in_new_api(true, "/alpha/v1/master/runs"));
        assert!(in_new_api(true, "/alpha/v1/server"));
        for path in ["/v6/master/sessions", "/alpha/v1", "/alpha/v10/server", "/v6/alpha/v1/server", "/"] {
            assert!(!in_new_api(true, path), "{path}");
        }
        assert!(!in_new_api(false, "/alpha/v1/master/runs"));
    }

    #[test]
    fn deprecated_paths() {
        assert!(is_deprecated("/v3/tenant/sessions"));
        assert!(is_deprecated("/v0"));
        assert!(is_deprecated("/v2/"));
        assert!(!is_deprecated("/v4/super-admin/log"));
        assert!(!is_deprecated("/v5/tenant/sessions"));
        assert!(!is_deprecated("/v6/sessions"));
        assert!(!is_deprecated("/v30/x"));
        assert!(!is_deprecated("/"));
    }
}
