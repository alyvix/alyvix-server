// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/{tenant_name}/testcases`: the test cases of a tenant, their revisions and their editing
//! leases. Viewers read; editors write.
//!
//! A test case file that a user sends is untrusted: it is read on the blocking pool, within the
//! limits of [`LIMITS`], and its hashes are checked before anything is stored. Its `testcase_id`
//! is the id of the test case.

use alyvix_format::{Kind, Limits, Sha256Digest};
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use chrono::{Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::error::{ApiError, ApiResult};
use crate::alpha::ingest::report;
use crate::alpha::packages::{Refused, check};
use crate::alpha::repositories::packages;
use crate::alpha::repositories::testcases::{self, Clash, Leased, NewRevision, Saved, clash};
use crate::alpha::schemas::{
    ErrorBody, LeaseInfo, LeaseRelease, LeaseTake, Paging, RevisionInfo, RevisionPage, TestcaseCreate, TestcaseInfo, TestcaseListed, TestcaseName, TestcasePage, TestcaseRename,
};
use crate::api::extract::{Read, Tenant, ValidJson, ValidPath, ValidQuery, Write};
use crate::state::AppState;

/// The largest test case file that is taken: the request body, and the archive itself.
pub const ARCHIVE_MAX_BYTES: usize = 64 * 1024 * 1024;
/// How large a test case file may be, packed and unpacked.
const LIMITS: Limits = Limits { max_archive_bytes: ARCHIVE_MAX_BYTES as u64, max_entries: 4096, max_entry_bytes: 128 * 1024 * 1024, max_total_bytes: 256 * 1024 * 1024 };
/// How long a lease lasts when it is not renewed.
const LEASE: Duration = Duration::minutes(2);

const NAME_TAKEN: &str = "The tenant has another test case with this name.";
const ID_TAKEN: &str = "A test case with the identifier of this file exists. Save a new revision of it, or save the file as a copy, which gives it a new identifier.";
const NO_BASE: &str = "If-Match must hold the content_sha256 of the head revision that the change is based on: 64 lowercase hexadecimal digits.";
const HEAD_CHANGED: &str = "The test case was saved by someone else in the meantime. Open the new head revision, then save again on top of it.";

#[derive(Deserialize)]
pub struct TestcasePath {
    pub testcase_id: Uuid,
}

#[derive(Deserialize)]
pub struct RevisionPath {
    testcase_id: Uuid,
    revision_id: Uuid,
}

fn name_or_id_taken(error: DbErr) -> ApiError {
    match clash(&error) {
        Some(Clash::Name) => ApiError::conflict("name_taken", NAME_TAKEN),
        Some(Clash::Id) => ApiError::conflict("testcase_exists", ID_TAKEN),
        None => error.into(),
    }
}

/// Reads a test case file on the blocking pool: its id and what a revision stores of it.
async fn read_archive(bytes: Bytes) -> ApiResult<(Uuid, NewRevision)> {
    // The turn goes with the reading, so a caller that leaves does not free it before the end.
    let turn = super::unpacking_turn().await?;
    let (read, _turn) = tokio::task::spawn_blocking(move || (report::read_testcase(&bytes, &LIMITS), turn)).await?;
    let (manifest, definition) = read.map_err(|invalid| ApiError::invalid("archive_invalid", invalid.to_string()))?;
    let new = NewRevision {
        logic_sha256: manifest.logic_sha256.0,
        content_sha256: manifest.content_sha256.0,
        archive: definition.archive,
        graph: definition.graph,
        required_capabilities: definition.required_capabilities,
        requirements: definition.requirements,
    };
    Ok((manifest.testcase_id, new))
}

/// Refuses a test case whose `requirements.txt` asks for a package that the allow list of the
/// tenant does not have with that version. The details name the packages, or the lines.
async fn check_packages(db: &impl ConnectionTrait, tenant_id: i32, new: &NewRevision) -> ApiResult<()> {
    let allowed = packages::of_tenant(db, tenant_id).await?;
    check(new.requirements.as_deref(), &allowed).map(drop).map_err(|refused| {
        let details: Vec<Value> = match &refused {
            Refused::RequirementsInvalid(lines) => lines.iter().map(|line| json!({"line": line})).collect(),
            Refused::PackageNotAllowed(pins) => pins.iter().map(|pin| json!({"package": pin.to_string()})).collect(),
        };
        ApiError::invalid(refused.code(), refused.to_string()).with_details(Value::Array(details))
    })
}

/// The content hash of `If-Match`, quoted as an entity tag or not.
fn based_on(headers: &HeaderMap) -> ApiResult<[u8; 32]> {
    let digest = headers.get(header::IF_MATCH).and_then(|value| value.to_str().ok()).and_then(|value| value.trim().trim_matches('"').parse::<Sha256Digest>().ok());
    digest.map(|digest| digest.0).ok_or_else(|| ApiError::new(StatusCode::PRECONDITION_REQUIRED, "if_match_missing", NO_BASE))
}

async fn create(db: &DatabaseConnection, tenant_id: i32, name: &TestcaseName, bytes: Bytes) -> ApiResult<TestcaseInfo> {
    let (testcase_id, new) = read_archive(bytes).await?;
    check_packages(db, tenant_id, &new).await?;
    let (testcase, head) = testcases::create(db, tenant_id, testcase_id, name.as_str(), new).await.map_err(name_or_id_taken)?;
    Ok(TestcaseInfo { testcase: testcase.into(), head: Some(head.into()), lease: None })
}

async fn read(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid) -> ApiResult<TestcaseInfo> {
    let testcase = testcases::find(db, tenant_id, testcase_id).await?.ok_or_else(ApiError::not_found)?;
    let head = match testcase.head_revision_id {
        Some(head_id) => testcases::revision(db, tenant_id, testcase_id, head_id).await?,
        None => None,
    };
    let lease = testcases::lease(db, tenant_id, testcase_id).await?;
    Ok(TestcaseInfo { testcase: testcase.into(), head: head.map(Into::into), lease: lease.map(Into::into) })
}

/// A page of the test cases of the tenant, each as [`read`] gives it.
async fn list(db: &impl ConnectionTrait, tenant_id: i32, paging: &Paging) -> ApiResult<TestcasePage> {
    let (page, next_offset) = paging.cut(testcases::list(db, tenant_id, paging.offset(), paging.rows()).await?);
    let (mut heads, mut leases) = testcases::heads_and_leases(db, &page).await?;
    let testcases = page
        .into_iter()
        .map(|testcase| TestcaseInfo { head: heads.remove(&testcase.id).map(Into::into), lease: leases.remove(&testcase.id).map(Into::into), testcase: testcase.into() })
        .collect();
    Ok(TestcasePage { testcases, next_offset })
}

async fn save(db: &DatabaseConnection, tenant_id: i32, testcase_id: Uuid, headers: &HeaderMap, bytes: Bytes) -> ApiResult<RevisionInfo> {
    let based_on = based_on(headers)?;
    let (archive_id, new) = read_archive(bytes).await?;
    if archive_id != testcase_id {
        return Err(ApiError::invalid("testcase_mismatch", "The file is of another test case: its identifier is not the one of the address."));
    }
    check_packages(db, tenant_id, &new).await?;
    match testcases::save_head(db, tenant_id, testcase_id, &based_on, new).await? {
        Saved::Head(revision) => Ok(revision.into()),
        Saved::Changed => Err(ApiError::new(StatusCode::PRECONDITION_FAILED, "head_changed", HEAD_CHANGED)),
        Saved::NotFound => Err(ApiError::not_found()),
    }
}

async fn take_lease(db: &DatabaseConnection, tenant_id: i32, testcase_id: Uuid, body: &LeaseTake) -> ApiResult<LeaseInfo> {
    match testcases::take_lease(db, tenant_id, testcase_id, body.holder.as_str(), body.client_id.as_str(), Utc::now() + LEASE).await? {
        Leased::Taken(lease) => Ok(lease.into()),
        Leased::Held(lease) => Err(ApiError::conflict("lease_held", format!("The test case is being edited by {} until {}.", lease.holder, lease.expires_at.to_rfc3339()))),
        Leased::NotFound => Err(ApiError::not_found()),
    }
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases", tag = "testcases", summary = "List the test cases of the tenant, by name",
    params(("tenant_name" = String, Path), Paging),
    responses((status = 200, body = TestcasePage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn list_testcases(scope: Tenant<Read>, ValidQuery(paging): ValidQuery<Paging>, State(state): State<AppState>) -> ApiResult<Json<TestcasePage>> {
    Ok(Json(list(&state.db, scope.tenant.id, &paging).await?))
}

#[utoipa::path(
    post, path = "/{tenant_name}/testcases", tag = "testcases", summary = "Create a test case from its file, with the file as first revision",
    params(("tenant_name" = String, Path), TestcaseCreate),
    request_body(content = Vec<u8>, content_type = "application/vnd.alyvix.testcase+zip", description = "The .alyvix file, at most 64 MiB"),
    responses(
        (status = 201, body = TestcaseInfo), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody),
        (status = 409, description = "The name is taken (`name_taken`), or a test case has the identifier of the file (`testcase_exists`)", body = ErrorBody),
        (status = 413, body = ErrorBody),
        (status = 422, description = "The name or the file is not valid, or its requirements.txt asks for packages that the allow list of the tenant does not have (`package_not_allowed`, `requirements_invalid`): the details name them; or the tenant uses all of its storage quota (`storage_full`)", body = ErrorBody)
    )
)]
pub async fn create_testcase(scope: Tenant<Write>, ValidQuery(query): ValidQuery<TestcaseCreate>, State(state): State<AppState>, bytes: Bytes) -> ApiResult<(StatusCode, Json<TestcaseInfo>)> {
    super::storage::room(&state, scope.tenant.id).await?;
    Ok((StatusCode::CREATED, Json(create(&state.db, scope.tenant.id, &query.name, bytes).await?)))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}", tag = "testcases", summary = "A test case, its head revision and who is editing it",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path)),
    responses((status = 200, body = TestcaseInfo), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn read_testcase(scope: Tenant<Read>, ValidPath(path): ValidPath<TestcasePath>, State(state): State<AppState>) -> ApiResult<Json<TestcaseInfo>> {
    Ok(Json(read(&state.db, scope.tenant.id, path.testcase_id).await?))
}

#[utoipa::path(
    patch, path = "/{tenant_name}/testcases/{testcase_id}", tag = "testcases", summary = "Rename a test case; its revisions, schedules and runs stay",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path)),
    request_body = TestcaseRename,
    responses(
        (status = 200, body = TestcaseListed), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The tenant has another test case with the name (`name_taken`)", body = ErrorBody),
        (status = 422, body = ErrorBody)
    )
)]
pub async fn rename_testcase(scope: Tenant<Write>, ValidPath(path): ValidPath<TestcasePath>, State(state): State<AppState>, ValidJson(body): ValidJson<TestcaseRename>) -> ApiResult<Json<TestcaseListed>> {
    let renamed = testcases::rename(&state.db, scope.tenant.id, path.testcase_id, body.name.as_str()).await.map_err(name_or_id_taken)?;
    Ok(Json(renamed.ok_or_else(ApiError::not_found)?.into()))
}

#[utoipa::path(
    delete, path = "/{tenant_name}/testcases/{testcase_id}", tag = "testcases", summary = "Delete a test case; its revisions and runs stay, and its name is free again",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path)),
    responses((status = 204), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn delete_testcase(scope: Tenant<Write>, ValidPath(path): ValidPath<TestcasePath>, State(state): State<AppState>) -> ApiResult<StatusCode> {
    if testcases::delete(&state.db, scope.tenant.id, path.testcase_id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::not_found()) }
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/revisions", tag = "testcases", summary = "The revisions of a test case, the newest first",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path), Paging),
    responses((status = 200, body = RevisionPage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn list_revisions(scope: Tenant<Read>, ValidPath(path): ValidPath<TestcasePath>, ValidQuery(paging): ValidQuery<Paging>, State(state): State<AppState>) -> ApiResult<Json<RevisionPage>> {
    let rows = testcases::revisions(&state.db, scope.tenant.id, path.testcase_id, paging.offset(), paging.rows()).await?.ok_or_else(ApiError::not_found)?;
    let (page, next_offset) = paging.cut(rows);
    Ok(Json(RevisionPage { revisions: page.into_iter().map(Into::into).collect(), next_offset }))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/revisions/{revision_id}", tag = "testcases", summary = "What a revision is, without its file and its graph",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path), ("revision_id" = Uuid, Path)),
    responses((status = 200, body = RevisionInfo), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn read_revision(scope: Tenant<Read>, ValidPath(path): ValidPath<RevisionPath>, State(state): State<AppState>) -> ApiResult<Json<RevisionInfo>> {
    let revision = testcases::revision(&state.db, scope.tenant.id, path.testcase_id, path.revision_id).await?.ok_or_else(ApiError::not_found)?;
    Ok(Json(revision.into()))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/revisions/{revision_id}/archive", tag = "testcases", summary = "The test case file of a revision",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path), ("revision_id" = Uuid, Path)),
    responses(
        (status = 200, body = Vec<u8>, content_type = "application/vnd.alyvix.testcase+zip", description = "The .alyvix file; its name is the name of the test case"),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)
    )
)]
pub async fn read_archive_file(scope: Tenant<Read>, ValidPath(path): ValidPath<RevisionPath>, State(state): State<AppState>) -> ApiResult<([(header::HeaderName, HeaderValue); 1], Vec<u8>)> {
    let archive = testcases::archive(&state.db, scope.tenant.id, path.testcase_id, path.revision_id).await?.ok_or_else(ApiError::not_found)?;
    Ok(([(header::CONTENT_TYPE, HeaderValue::from_static(Kind::Testcase.media_type()))], archive))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/revisions/{revision_id}/graph", tag = "testcases", summary = "The graph of a revision: testcase.json and layout.json",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path), ("revision_id" = Uuid, Path)),
    responses((status = 200, body = Object, description = "`{\"testcase\": ..., \"layout\": ...}`"), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn read_graph(scope: Tenant<Read>, ValidPath(path): ValidPath<RevisionPath>, State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let graph = testcases::graph(&state.db, scope.tenant.id, path.testcase_id, path.revision_id).await?.ok_or_else(ApiError::not_found)?;
    Ok(Json(graph))
}

#[utoipa::path(
    put, path = "/{tenant_name}/testcases/{testcase_id}/head", tag = "testcases", summary = "Save a test case file as the new head revision",
    params(
        ("tenant_name" = String, Path), ("testcase_id" = Uuid, Path),
        ("If-Match" = String, Header, description = "The content_sha256 of the head revision that the change is based on")
    ),
    request_body(content = Vec<u8>, content_type = "application/vnd.alyvix.testcase+zip", description = "The .alyvix file, at most 64 MiB"),
    responses(
        (status = 200, description = "The head revision: a new one, or the one with the same content", body = RevisionInfo),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 412, description = "The head is not the revision of If-Match: someone else saved in the meantime (`head_changed`)", body = ErrorBody),
        (status = 413, body = ErrorBody),
        (status = 422, description = "The file is not valid, of another test case, or its requirements.txt asks for packages that the allow list of the tenant does not have (`package_not_allowed`, `requirements_invalid`): the details name them; or the tenant uses all of its storage quota (`storage_full`)", body = ErrorBody),
        (status = 428, description = "If-Match is missing or not a content hash", body = ErrorBody)
    )
)]
pub async fn save_head(scope: Tenant<Write>, ValidPath(path): ValidPath<TestcasePath>, State(state): State<AppState>, headers: HeaderMap, bytes: Bytes) -> ApiResult<Json<RevisionInfo>> {
    super::storage::room(&state, scope.tenant.id).await?;
    Ok(Json(save(&state.db, scope.tenant.id, path.testcase_id, &headers, bytes).await?))
}

#[utoipa::path(
    put, path = "/{tenant_name}/testcases/{testcase_id}/lease", tag = "testcases", summary = "Take or renew the editing lease of a test case for two minutes",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path)),
    request_body = LeaseTake,
    responses(
        (status = 200, body = LeaseInfo), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "Another editor holds the lease (`lease_held`): the message says who", body = ErrorBody),
        (status = 422, body = ErrorBody)
    )
)]
pub async fn put_lease(scope: Tenant<Write>, ValidPath(path): ValidPath<TestcasePath>, State(state): State<AppState>, ValidJson(body): ValidJson<LeaseTake>) -> ApiResult<Json<LeaseInfo>> {
    Ok(Json(take_lease(&state.db, scope.tenant.id, path.testcase_id, &body).await?))
}

#[utoipa::path(
    delete, path = "/{tenant_name}/testcases/{testcase_id}/lease", tag = "testcases", summary = "End the editing lease of the editor; a lease of another editor stays",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path), LeaseRelease),
    responses((status = 204), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn delete_lease(scope: Tenant<Write>, ValidPath(path): ValidPath<TestcasePath>, ValidQuery(query): ValidQuery<LeaseRelease>, State(state): State<AppState>) -> ApiResult<StatusCode> {
    if testcases::release_lease(&state.db, scope.tenant.id, path.testcase_id, query.client_id.as_str()).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::not_found()) }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use alyvix_format::Archive;
    use sea_orm::{ActiveModelTrait, ActiveValue, EntityTrait};
    use serde_json::json;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::edit_leases;
    use crate::alpha::entities::enums::RevisionOrigin;
    use crate::entities::tenants;

    /// A file of the fixtures of the runtime repository, which is checked out next to this one.
    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives").join(name)).unwrap()
    }

    /// The test case of the fixtures with another identifier, another file (a path and its text),
    /// or both.
    fn variant(testcase_id: Option<Uuid>, file: Option<(&str, &str)>) -> Bytes {
        let mut archive = Archive::read(&fixture("portal_login.alyvix"), &Limits::default()).unwrap();
        if let Some((path, text)) = file {
            archive.insert(path, text.as_bytes().to_vec()).unwrap();
            archive.seal().unwrap();
        }
        if let Some(testcase_id) = testcase_id {
            let mut manifest = archive.testcase_manifest().unwrap();
            manifest.testcase_id = testcase_id;
            archive.set_testcase_manifest(&manifest).unwrap();
        }
        Bytes::from(archive.to_bytes().unwrap())
    }

    fn name(value: &str) -> TestcaseName {
        TestcaseName::try_from(value.to_owned()).unwrap()
    }

    fn refused<T: std::fmt::Debug>(result: ApiResult<T>) -> (StatusCode, &'static str) {
        let error = result.expect_err("refused");
        (error.status, error.code)
    }

    fn if_match(hash: &str) -> HeaderMap {
        HeaderMap::from_iter([(header::IF_MATCH, HeaderValue::from_str(&format!("\"{hash}\"")).unwrap())])
    }

    fn lease_of(holder: &str, client_id: &str) -> LeaseTake {
        serde_json::from_value(json!({"holder": holder, "client_id": client_id})).unwrap()
    }

    async fn tenant(db: &DatabaseConnection, name: &str) -> i32 {
        tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_test_case_is_created_from_its_file_named_listed_and_deleted_only_in_its_tenant() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others) = (tenant(db, "ours").await, tenant(db, "others").await);
        let file = Bytes::from(fixture("portal_login.alyvix"));

        let created = create(db, ours, &name("portal_login"), file.clone()).await.unwrap();
        let id = created.testcase.id;
        let head = created.head.unwrap();
        assert_eq!((head.origin, head.parent_revision_id, head.testcase_id, created.testcase.head_revision_id), (RevisionOrigin::Editor, None, id, Some(head.id)));
        // The file stored is the one sent, written again: it reads back with the same hashes.
        let stored = testcases::archive(db, ours, id, head.id).await.unwrap().unwrap();
        let manifest = Archive::read(&stored, &Limits::default()).unwrap().testcase_manifest().unwrap();
        assert_eq!((manifest.testcase_id, manifest.content_sha256.to_string()), (id, head.content_sha256.clone()));

        // The identifier of the file is taken, in this tenant and in any other; the name in this one.
        assert_eq!(refused(create(db, ours, &name("again"), file.clone()).await), (StatusCode::CONFLICT, "testcase_exists"));
        assert_eq!(refused(create(db, others, &name("portal_login"), file.clone()).await), (StatusCode::CONFLICT, "testcase_exists"));
        assert_eq!(refused(create(db, ours, &name("portal_login"), variant(Some(Uuid::new_v4()), None)).await), (StatusCode::CONFLICT, "name_taken"));
        // A report, a cut file or no file at all is not a test case.
        for bytes in [Bytes::from(fixture("portal_login_timeout.report.alyvix")), file.slice(..200), Bytes::new()] {
            assert_eq!(refused(create(db, ours, &name("broken"), bytes).await), (StatusCode::UNPROCESSABLE_ENTITY, "archive_invalid"));
        }
        // A file whose content does not have the hashes of its manifest.
        let mut changed = Archive::read(&file, &Limits::default()).unwrap();
        changed.insert("testcase.json", b"{}".to_vec()).unwrap();
        assert_eq!(refused(create(db, ours, &name("broken"), Bytes::from(changed.to_bytes().unwrap())).await), (StatusCode::UNPROCESSABLE_ENTITY, "archive_invalid"));

        // Another tenant does not see, rename or delete it.
        assert_eq!(refused(read(db, others, id).await), (StatusCode::NOT_FOUND, "not_found"));
        assert!(testcases::list(db, others, 0, 10).await.unwrap().is_empty());
        assert!(testcases::rename(db, others, id, "taken over").await.unwrap().is_none());
        assert!(!testcases::delete(db, others, id).await.unwrap());

        let second = create(db, ours, &name("a_second"), variant(Some(Uuid::new_v4()), None)).await.unwrap().testcase.id;
        let page = |query: Value| async move { list(db, ours, &serde_json::from_value(query).unwrap()).await.unwrap() };
        let first = page(json!({"limit": 1})).await;
        assert_eq!((first.testcases.len(), first.testcases[0].testcase.id, first.next_offset), (1, second, Some(1)));
        assert!(first.testcases[0].head.as_ref().is_some_and(|head| head.testcase_id == second));
        let rest = page(json!({"limit": 1, "offset": 1})).await;
        assert_eq!((rest.testcases[0].testcase.id, rest.next_offset), (id, None));

        let renamed = testcases::rename(db, ours, id, "a_second").await;
        assert_eq!(clash(&renamed.unwrap_err()), Some(Clash::Name));
        assert_eq!(testcases::rename(db, ours, id, "portal login").await.unwrap().unwrap().name, "portal login");

        assert!(testcases::delete(db, ours, id).await.unwrap());
        assert!(!testcases::delete(db, ours, id).await.unwrap());
        assert_eq!(refused(read(db, ours, id).await), (StatusCode::NOT_FOUND, "not_found"));
        assert!(testcases::revisions(db, ours, id, 0, 10).await.unwrap().is_none());
        // Its name is free again; its revisions stay, for its old runs.
        create(db, ours, &name("portal login"), variant(Some(Uuid::new_v4()), None)).await.unwrap();
        assert_eq!(testcase_revisions_count(db, id).await, 1);
        database.drop().await;
    }

    async fn testcase_revisions_count(db: &DatabaseConnection, testcase_id: Uuid) -> usize {
        use crate::alpha::entities::testcase_revisions;
        use sea_orm::{ColumnTrait, QueryFilter};
        testcase_revisions::Entity::find().filter(testcase_revisions::Column::TestcaseId.eq(testcase_id)).all(db).await.unwrap().len()
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_new_head_is_saved_only_on_top_of_the_head_it_was_based_on() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others) = (tenant(db, "ours").await, tenant(db, "others").await);
        let created = create(db, ours, &name("portal_login"), Bytes::from(fixture("portal_login.alyvix"))).await.unwrap();
        let (id, first) = (created.testcase.id, created.head.unwrap());
        let moved = variant(None, Some(("layout.json", r#"{"moved": true}"#)));

        assert_eq!(refused(save(db, ours, id, &HeaderMap::new(), moved.clone()).await), (StatusCode::PRECONDITION_REQUIRED, "if_match_missing"));
        assert_eq!(refused(save(db, ours, id, &if_match("not a hash"), moved.clone()).await), (StatusCode::PRECONDITION_REQUIRED, "if_match_missing"));
        assert_eq!(refused(save(db, ours, id, &if_match(&"0".repeat(64)), moved.clone()).await), (StatusCode::PRECONDITION_FAILED, "head_changed"));
        assert_eq!(refused(save(db, ours, id, &if_match(&first.content_sha256), variant(Some(Uuid::new_v4()), None)).await), (StatusCode::UNPROCESSABLE_ENTITY, "testcase_mismatch"));
        assert_eq!(refused(save(db, others, id, &if_match(&first.content_sha256), moved.clone()).await), (StatusCode::NOT_FOUND, "not_found"));

        let second = save(db, ours, id, &if_match(&first.content_sha256), moved.clone()).await.unwrap();
        assert_eq!((second.parent_revision_id, second.logic_sha256 == first.logic_sha256), (Some(first.id), true));
        assert_ne!(second.content_sha256, first.content_sha256);
        // Someone who started from the first revision is too late.
        assert_eq!(refused(save(db, ours, id, &if_match(&first.content_sha256), variant(None, Some(("layout.json", "{}")))).await), (StatusCode::PRECONDITION_FAILED, "head_changed"));
        // The same content again changes nothing; the content of the first revision makes it the head again.
        assert_eq!(save(db, ours, id, &if_match(&second.content_sha256), moved).await.unwrap().id, second.id);
        let back = save(db, ours, id, &if_match(&second.content_sha256), Bytes::from(fixture("portal_login.alyvix"))).await.unwrap();
        assert_eq!(back.id, first.id);
        assert_eq!(read(db, ours, id).await.unwrap().head.unwrap().id, first.id);

        // The revisions, the newest first, and their file and graph: for this tenant only.
        let revisions: Vec<Uuid> = testcases::revisions(db, ours, id, 0, 10).await.unwrap().unwrap().into_iter().map(|revision| revision.id).collect();
        assert_eq!(revisions, [second.id, first.id]);
        assert!(testcases::revisions(db, others, id, 0, 10).await.unwrap().is_none());
        assert_eq!(testcases::revision(db, ours, id, second.id).await.unwrap().unwrap().id, second.id);
        assert!(testcases::graph(db, ours, id, second.id).await.unwrap().unwrap()["testcase"].is_object());
        assert!(testcases::revision(db, others, id, second.id).await.unwrap().is_none());
        assert!(testcases::archive(db, others, id, second.id).await.unwrap().is_none());
        assert!(testcases::graph(db, others, id, second.id).await.unwrap().is_none());
        // A revision is found only under its own test case.
        let other_testcase = create(db, ours, &name("other"), variant(Some(Uuid::new_v4()), None)).await.unwrap().testcase.id;
        assert!(testcases::revision(db, ours, other_testcase, second.id).await.unwrap().is_none());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_test_case_is_saved_only_with_the_python_packages_that_its_tenant_allows() {
        use crate::alpha::entities::testcase_revisions;
        use crate::alpha::repositories::packages::Allowed;

        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others) = (tenant(db, "ours").await, tenant(db, "others").await);
        let numpy = |version: &str| vec![Allowed { name: "numpy".to_owned(), version: version.to_owned(), hashes: vec![[7; 32]] }];
        let (id, text) = (Uuid::new_v4(), "# pinned\nNumPy==2.0.0\n");
        let asking = |text: &str| variant(Some(id), Some(("requirements.txt", text)));

        // Only the allow list of another tenant has the package: it does not count.
        packages::replace(db, others, numpy("2.0.0")).await.unwrap();
        assert_eq!(refused(create(db, ours, &name("numbers"), asking(text)).await), (StatusCode::UNPROCESSABLE_ENTITY, "package_not_allowed"));
        assert_eq!(refused(create(db, ours, &name("numbers"), asking("numpy>=2\n")).await), (StatusCode::UNPROCESSABLE_ENTITY, "requirements_invalid"));
        packages::replace(db, ours, numpy("1.0.0")).await.unwrap();
        assert_eq!(refused(create(db, ours, &name("numbers"), asking(text)).await), (StatusCode::UNPROCESSABLE_ENTITY, "package_not_allowed"));

        // With the version in the list the test case is saved, with the text of the file.
        packages::replace(db, ours, numpy("2.0.0")).await.unwrap();
        let head = create(db, ours, &name("numbers"), asking(text)).await.unwrap().head.unwrap();
        let stored = testcase_revisions::Entity::find_by_id(head.id).one(db).await.unwrap().unwrap();
        assert_eq!(stored.requirements.as_deref(), Some(text));
        // A new head with another version is refused, and the head stays.
        assert_eq!(refused(save(db, ours, id, &if_match(&head.content_sha256), asking("numpy==2.1.0\n")).await), (StatusCode::UNPROCESSABLE_ENTITY, "package_not_allowed"));
        assert_eq!(read(db, ours, id).await.unwrap().head.unwrap().id, head.id);
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_lease_is_held_by_one_editor_until_it_ends_or_is_released() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others) = (tenant(db, "ours").await, tenant(db, "others").await);
        let id = create(db, ours, &name("portal_login"), Bytes::from(fixture("portal_login.alyvix"))).await.unwrap().testcase.id;
        let (ada, bob) = (lease_of("Ada", "studio-a"), lease_of("Bob", "studio-b"));

        let taken = take_lease(db, ours, id, &ada).await.unwrap();
        assert!(taken.expires_at > Utc::now() && taken.holder == "Ada");
        assert_eq!(refused(take_lease(db, ours, id, &bob).await), (StatusCode::CONFLICT, "lease_held"));
        assert!(take_lease(db, ours, id, &ada).await.unwrap().expires_at >= taken.expires_at);
        assert_eq!(read(db, ours, id).await.unwrap().lease.unwrap().holder, "Ada");
        // The list gives each test case as the read of one test case does: with its head and its lease.
        let paging: Paging = serde_json::from_value(json!({})).unwrap();
        let one = serde_json::to_value(read(db, ours, id).await.unwrap()).unwrap();
        assert_eq!(serde_json::to_value(list(db, ours, &paging).await.unwrap().testcases).unwrap(), json!([one]));
        assert!(list(db, others, &paging).await.unwrap().testcases.is_empty());
        assert_eq!(refused(take_lease(db, others, id, &bob).await), (StatusCode::NOT_FOUND, "not_found"));
        assert!(!testcases::release_lease(db, others, id, "studio-a").await.unwrap());
        assert!(testcases::lease(db, others, id).await.unwrap().is_none());

        // Another editor cannot end it; its holder can.
        assert!(testcases::release_lease(db, ours, id, "studio-b").await.unwrap());
        assert!(testcases::lease(db, ours, id).await.unwrap().is_some());
        assert!(testcases::release_lease(db, ours, id, "studio-a").await.unwrap());
        assert!(read(db, ours, id).await.unwrap().lease.is_none());

        // A lease that ended is free for another editor.
        take_lease(db, ours, id, &bob).await.unwrap();
        let mut ended: edit_leases::ActiveModel = edit_leases::Entity::find_by_id(id).one(db).await.unwrap().unwrap().into();
        ended.expires_at = ActiveValue::Set(Utc::now() - Duration::seconds(1));
        ended.update(db).await.unwrap();
        assert!(read(db, ours, id).await.unwrap().lease.is_none());
        assert!(list(db, ours, &paging).await.unwrap().testcases[0].lease.is_none());
        assert_eq!(take_lease(db, ours, id, &ada).await.unwrap().client_id, "studio-a");
        database.drop().await;
    }
}
