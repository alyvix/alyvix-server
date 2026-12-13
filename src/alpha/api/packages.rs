// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/super-admin/tenants/{tenant_id}/packages`: the allow list of the Python packages that the
//! code nodes of the test cases of a tenant may use, for administrators only. A test case that
//! asks for a package outside the list, or for another version, is refused when it is saved and
//! when it runs.
//!
//! The list is JSON, or with `text/plain` a requirements file with hashes, the format of
//! `pip-compile --generate-hashes` and `uv pip compile --generate-hashes`: a list is made by one
//! of those tools, downloaded, changed and sent again.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Request, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use sea_orm::{DatabaseConnection, EntityTrait};
use serde::Deserialize;
use serde_json::{Value, json};

use super::error::{ApiError, ApiResult};
use crate::alpha::entities::tenant_packages;
use crate::alpha::packages::{WrongLine, write_hashed};
use crate::alpha::repositories::packages;
use crate::alpha::schemas::{ErrorBody, PackageBody, PackageList, PackagesBody};
use crate::api::extract::{RequireAdmin, ValidJson, ValidPath};
use crate::entities::tenants;
use crate::state::AppState;

const TEXT: &str = "text/plain";

#[derive(Deserialize)]
pub struct TenantPath {
    tenant_id: i32,
}

/// The media types that a header names, in lower case and without their parameters.
fn media_types(headers: &HeaderMap, name: header::HeaderName) -> Vec<String> {
    let values = headers.get_all(name).into_iter().filter_map(|value| value.to_str().ok());
    values.flat_map(|value| value.split(',')).map(|range| range.split(';').next().unwrap_or_default().trim().to_ascii_lowercase()).collect()
}

/// The list as the client asks for it: as text when it accepts text and not JSON.
fn answer(rows: Vec<tenant_packages::Model>, headers: &HeaderMap) -> Response {
    let accepted = media_types(headers, header::ACCEPT);
    if accepted.iter().any(|media| media == TEXT) && !accepted.iter().any(|media| media == "application/json") {
        return ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], write_hashed(&rows)).into_response();
    }
    Json(PackageList { packages: rows.into_iter().map(Into::into).collect() }).into_response()
}

/// The allow list from a requirements file with hashes.
fn from_text(bytes: &[u8]) -> ApiResult<PackagesBody> {
    let text = std::str::from_utf8(bytes).map_err(|_| ApiError::invalid("invalid_request", "The allow list is not text in UTF-8."))?;
    PackagesBody::from_hashed(text).map_err(|wrong: Vec<WrongLine>| {
        let numbers = wrong.iter().map(|line| line.line.to_string()).collect::<Vec<String>>().join(", ");
        let details = wrong.iter().map(|line| json!({"line": line.line, "message": line.reason})).collect();
        let lines = if wrong.len() == 1 { "line" } else { "lines" };
        ApiError::invalid("invalid_request", format!("The allow list cannot be used: see {lines} {numbers}. The details say why.")).with_details(Value::Array(details))
    })
}

/// A new allow list: JSON, or with `Content-Type: text/plain` a requirements file with hashes.
pub struct NewList(PackagesBody);

impl<S: Send + Sync> FromRequest<S> for NewList {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        if media_types(request.headers(), header::CONTENT_TYPE).first().map(String::as_str) != Some(TEXT) {
            let ValidJson(body) = ValidJson::from_request(request, state).await.map_err(IntoResponse::into_response)?;
            return Ok(Self(body));
        }
        let bytes = Bytes::from_request(request, state).await.map_err(IntoResponse::into_response)?;
        from_text(&bytes).map(Self).map_err(IntoResponse::into_response)
    }
}

async fn read(db: &DatabaseConnection, tenant_id: i32) -> ApiResult<Vec<tenant_packages::Model>> {
    tenants::Entity::find_by_id(tenant_id).one(db).await?.ok_or_else(ApiError::not_found)?;
    Ok(packages::of_tenant(db, tenant_id).await?)
}

async fn replace(db: &DatabaseConnection, tenant_id: i32, body: PackagesBody) -> ApiResult<Vec<tenant_packages::Model>> {
    tenants::Entity::find_by_id(tenant_id).one(db).await?.ok_or_else(ApiError::not_found)?;
    let allowed = body.packages.into_inner().into_iter().map(PackageBody::into_allowed).collect();
    Ok(packages::replace(db, tenant_id, allowed).await?)
}

#[utoipa::path(
    get, path = "/super-admin/tenants/{tenant_id}/packages", tag = "packages", summary = "The allow list of the Python packages of a tenant",
    description = "With `Accept: text/plain` the list is a requirements file with hashes: each package as `name==version`, then one `--hash=sha256:` on a line.",
    params(("tenant_id" = i32, Path)),
    responses((status = 200, content((PackageList = "application/json"), (String = "text/plain"))), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn list_packages(_: RequireAdmin, ValidPath(path): ValidPath<TenantPath>, State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    Ok(answer(read(&state.db, path.tenant_id).await?, &headers))
}

#[utoipa::path(
    put, path = "/super-admin/tenants/{tenant_id}/packages", tag = "packages", summary = "Replace the allow list of the Python packages of a tenant",
    description = "The body is JSON, or with `Content-Type: text/plain` a requirements file with hashes as `pip-compile --generate-hashes` and `uv pip compile --generate-hashes` write it; a line that cannot be used is 422 with its number in the details. The answer follows `Accept`, as for `GET`. The test cases that are stored stay as they are; a run whose packages are no longer in the list fails with `package_not_allowed`.",
    params(("tenant_id" = i32, Path)),
    request_body(content((PackagesBody = "application/json"), (String = "text/plain"))),
    responses((status = 200, content((PackageList = "application/json"), (String = "text/plain"))), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn replace_packages(_: RequireAdmin, ValidPath(path): ValidPath<TenantPath>, State(state): State<AppState>, headers: HeaderMap, NewList(body): NewList) -> ApiResult<Response> {
    Ok(answer(replace(&state.db, path.tenant_id, body).await?, &headers))
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::{HeaderValue, StatusCode};
    use sea_orm::{ActiveModelTrait, ActiveValue};

    use super::*;
    use crate::alpha::db::testing::TestDatabase;

    fn body(value: Value) -> PackagesBody {
        serde_json::from_value(value).unwrap()
    }

    fn accepting(media: &str) -> HeaderMap {
        HeaderMap::from_iter([(header::ACCEPT, HeaderValue::from_str(media).unwrap())])
    }

    async fn text_of(response: Response) -> (String, String) {
        let media = response.headers()[header::CONTENT_TYPE].to_str().unwrap().to_owned();
        (media, String::from_utf8(to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap())
    }

    #[test]
    fn a_wrong_text_list_names_its_lines_and_why() {
        let wrong = from_text(b"requests==2.32.0\n--index-url https://example.com/simple\n").unwrap_err();
        assert_eq!((wrong.status, wrong.code), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"));
        let said = format!("{wrong:?}");
        for part in ["lines 1, 2.", "\"line\": Number(2)", "an option such as --index-url", "at least one hash"] {
            assert!(said.contains(part), "{part} in {said}");
        }
        assert_eq!(from_text(b"\xff").unwrap_err().code, "invalid_request");
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_allow_list_of_a_tenant_is_replaced_whole_and_only_for_it() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant = |name: &str| tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db);
        let (ours, others) = (tenant("ours").await.unwrap().id, tenant("others").await.unwrap().id);
        let (first, second) = ("ab".repeat(32), "0c".repeat(32));

        let list = replace(db, ours, body(json!({"packages": [{"name": "Ruamel_Yaml", "version": "0.18.6", "hashes": [first, second]}, {"name": "requests", "version": "2.32.0", "hashes": [first]}]}))).await.unwrap();
        let names: Vec<(&str, &str)> = list.iter().map(|package| (package.name.as_str(), package.version.as_str())).collect();
        assert_eq!(names, [("requests", "2.32.0"), ("ruamel-yaml", "0.18.6")]);
        // The hashes are kept sorted.
        assert_eq!(list[1].hashes, [vec![0x0c; 32], vec![0xab; 32]]);
        replace(db, others, body(json!({"packages": [{"name": "numpy", "version": "2.0.0", "hashes": [first]}]}))).await.unwrap();

        // A new list takes the place of the old one; the list of the other tenant stays.
        let list = replace(db, ours, body(json!({"packages": [{"name": "requests", "version": "2.31.0", "hashes": [first]}]}))).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(read(db, ours).await.unwrap()[0].version, "2.31.0");
        assert_eq!(read(db, others).await.unwrap()[0].name, "numpy");
        assert!(replace(db, ours, body(json!({"packages": []}))).await.unwrap().is_empty());
        assert_eq!(read(db, others).await.unwrap().len(), 1);

        for result in [read(db, i32::MAX).await, replace(db, i32::MAX, body(json!({"packages": []}))).await] {
            assert_eq!(result.unwrap_err().status, StatusCode::NOT_FOUND);
        }
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_allow_list_is_read_and_written_as_a_requirements_file_with_hashes() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let ours = tenants::ActiveModel { name: ActiveValue::Set("ours".to_owned()), ..Default::default() }.insert(db).await.unwrap().id;
        let (first, second) = ("ab".repeat(32), "0c".repeat(32));
        let compiled = format!(
            "#\n# This file is autogenerated by pip-compile\n#\nNumPy==2.1.0 ; python_version >= \"3.10\" \\\n    --hash=sha256:{first} \\\n    --hash=sha256:{second}\n    # via -r requirements.in\nrequests==2.32.0 --hash=sha256:{first}\n"
        );

        let stored = replace(db, ours, from_text(compiled.as_bytes()).unwrap()).await.unwrap();
        let (media, text) = text_of(answer(stored, &accepting("text/plain"))).await;
        let written = format!("numpy==2.1.0 \\\n    --hash=sha256:{second} \\\n    --hash=sha256:{first}\nrequests==2.32.0 \\\n    --hash=sha256:{first}\n");
        assert_eq!((media.as_str(), text.as_str()), ("text/plain; charset=utf-8", written.as_str()));

        // What is downloaded is sent again as it is, and the same list comes back, also as JSON.
        let again = replace(db, ours, from_text(text.as_bytes()).unwrap()).await.unwrap();
        assert_eq!(text_of(answer(again, &accepting("text/plain"))).await.1, written);
        for json_wanted in [HeaderMap::new(), accepting("*/*"), accepting("text/plain, application/json")] {
            let (media, text) = text_of(answer(read(db, ours).await.unwrap(), &json_wanted)).await;
            let list: Value = serde_json::from_str(&text).unwrap();
            assert_eq!((media.as_str(), &list["packages"][0]["hashes"]), ("application/json", &json!([second, first])));
        }
        database.drop().await;
    }
}
