// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/{tenant_name}/files`: the files that the file parameters of the runs of a tenant get. Only
//! editors manage them, as the secrets. No route gives the content of a file back: the list says
//! its size and its SHA-256.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use sea_orm::DatabaseConnection;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::error::{ApiError, ApiResult};
use crate::alpha::repositories::files::{self, COUNT_MAX, NewFile, Put};
use crate::alpha::schemas::{ErrorBody, FileList, FileName, FileUpload, ParameterName};
use crate::api::extract::{Tenant, ValidPath, ValidQuery, Write};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct FilePath {
    name: ParameterName,
}

/// Checks and stores a file of the tenant. The hash is made on the blocking pool.
async fn store(db: &DatabaseConnection, tenant_id: i32, name: ParameterName, file_name: FileName, bytes: Bytes) -> ApiResult<()> {
    if bytes.is_empty() {
        return Err(ApiError::invalid("invalid_request", "The file is empty: the body of the request must be its bytes."));
    }
    let (sha256, content) = tokio::task::spawn_blocking(move || {
        let sha256: [u8; 32] = Sha256::digest(&bytes).into();
        (sha256, Vec::from(bytes))
    })
    .await?;
    match files::put(db, tenant_id, NewFile { name: name.into_inner(), file_name: file_name.into_inner(), sha256, content }).await? {
        Put::Stored => Ok(()),
        Put::TooMany => Err(ApiError::invalid("too_many_files", format!("The tenant has {COUNT_MAX} files, the most it may have. Delete one that is not used, then try again."))),
        Put::TooLarge => Err(ApiError::invalid("files_too_large", "With this file the files of the tenant would take more than 64 MiB. Delete one that is not used, then try again.")),
    }
}

#[utoipa::path(
    get, path = "/{tenant_name}/files", tag = "parameters", summary = "The files of the tenant, without their content",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = FileList), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody))
)]
pub async fn list_files(scope: Tenant<Write>, State(state): State<AppState>) -> ApiResult<Json<FileList>> {
    Ok(Json(FileList { files: files::list(&state.db, scope.tenant.id).await?.into_iter().map(Into::into).collect() }))
}

#[utoipa::path(
    put, path = "/{tenant_name}/files/{name}", tag = "parameters", summary = "Store a file of the tenant, in the place of the one with its name",
    params(("tenant_name" = String, Path), ("name" = String, Path), FileUpload),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The bytes of the file, 1 byte to 10 MiB"),
    responses(
        (status = 204), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 413, body = ErrorBody),
        (status = 422, description = "The name, the file name or the file is not valid; or the tenant has 100 files already (`too_many_files`), or its files would take more than 64 MiB (`files_too_large`), or it uses all of its storage quota (`storage_full`)", body = ErrorBody)
    )
)]
pub async fn put_file(scope: Tenant<Write>, ValidPath(path): ValidPath<FilePath>, ValidQuery(query): ValidQuery<FileUpload>, State(state): State<AppState>, bytes: Bytes) -> ApiResult<StatusCode> {
    super::storage::room(&state, scope.tenant.id).await?;
    store(&state.db, scope.tenant.id, path.name, query.file_name, bytes).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    delete, path = "/{tenant_name}/files/{name}", tag = "parameters", summary = "Delete a file of the tenant",
    params(("tenant_name" = String, Path), ("name" = String, Path)),
    responses((status = 204), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn delete_file(scope: Tenant<Write>, ValidPath(path): ValidPath<FilePath>, State(state): State<AppState>) -> ApiResult<StatusCode> {
    if files::delete(&state.db, scope.tenant.id, &path.name.into_inner()).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::not_found()) }
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait, ActiveValue, EntityTrait};

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::repositories::files::{FILE_MAX_BYTES, TOTAL_MAX_BYTES};
    use crate::entities::tenants;
    use crate::platform::identity::hex;

    fn refused(result: ApiResult<()>) -> (StatusCode, &'static str) {
        let error = result.expect_err("refused");
        (error.status, error.code)
    }

    fn named(name: &str) -> ParameterName {
        ParameterName::try_from(name.to_owned()).unwrap()
    }

    fn file_name(name: &str) -> FileName {
        FileName::try_from(name.to_owned()).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_files_of_a_tenant_are_stored_replaced_and_deleted_only_in_it() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant = |name: &str| tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db);
        let (ours, others) = (tenant("ours").await.unwrap().id, tenant("others").await.unwrap().id);

        store(db, ours, named("customers"), file_name("customers.csv"), Bytes::from_static(b"id;name\n1;Ada\n")).await.unwrap();
        let listed = files::list(db, ours).await.unwrap();
        let sha256: [u8; 32] = Sha256::digest(b"id;name\n1;Ada\n").into();
        assert_eq!((listed.len(), listed[0].file_name.as_str(), listed[0].size_bytes, hex(&listed[0].sha256)), (1, "customers.csv", 14, hex(&sha256)));

        // The same name takes the place of the file, with its new file name.
        store(db, ours, named("customers"), file_name("Kunden.CSV"), Bytes::from_static(b"x")).await.unwrap();
        let replaced = files::list(db, ours).await.unwrap();
        assert_eq!((replaced.len(), replaced[0].file_name.as_str(), replaced[0].size_bytes), (1, "Kunden.CSV", 1));
        assert!(replaced[0].updated_at >= listed[0].updated_at);
        assert_eq!(files::for_run(db, ours, &["customers".to_owned(), "missing".to_owned()]).await.unwrap()[0].content, b"x");

        // An empty file is refused. Another tenant sees nothing, uses nothing and deletes nothing.
        assert_eq!(refused(store(db, ours, named("empty"), file_name("a.txt"), Bytes::new()).await), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"));
        assert!(files::list(db, others).await.unwrap().is_empty());
        assert!(files::for_run(db, others, &["customers".to_owned()]).await.unwrap().is_empty());
        assert!(!files::delete(db, others, "customers").await.unwrap());
        assert!(files::delete(db, ours, "customers").await.unwrap());
        assert!(!files::delete(db, ours, "customers").await.unwrap());

        // A deleted tenant takes its files with it.
        store(db, others, named("theirs"), file_name("t.txt"), Bytes::from_static(b"t")).await.unwrap();
        tenants::Entity::delete_by_id(others).exec(db).await.unwrap();
        assert!(files::list(db, others).await.unwrap().is_empty());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_tenant_has_a_limited_number_of_files_and_bytes() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let ours = tenants::ActiveModel { name: ActiveValue::Set("ours".to_owned()), ..Default::default() }.insert(db).await.unwrap().id;

        // Uploads at the same time count each other.
        let uploads = (0..=COUNT_MAX).map(|number| {
            let db = db.clone();
            tokio::spawn(async move { store(&db, ours, named(&format!("file_{number}")), file_name("f.txt"), Bytes::from_static(b"1")).await.map_err(|error| error.code) })
        });
        let mut refusals = Vec::new();
        for upload in uploads.collect::<Vec<_>>() {
            if let Err(code) = upload.await.unwrap() {
                refusals.push(code);
            }
        }
        assert_eq!(refusals, ["too_many_files"]);
        let names: Vec<String> = files::list(db, ours).await.unwrap().into_iter().map(|file| file.name).collect();
        assert_eq!(names.len(), COUNT_MAX);
        // A new file for a name that is there is not one more.
        store(db, ours, named(&names[0]), file_name("f.txt"), Bytes::from_static(b"2")).await.unwrap();

        // Six files of 10 MiB, 93 of one byte, and a seventh that takes one byte more than the
        // rest: the bytes are over the limit of the tenant.
        let largest = vec![7_u8; usize::try_from(FILE_MAX_BYTES).unwrap()];
        for name in &names[..6] {
            store(db, ours, named(name), file_name("big.bin"), Bytes::from(largest.clone())).await.unwrap();
        }
        let room = TOTAL_MAX_BYTES - 6 * FILE_MAX_BYTES - (COUNT_MAX as u64 - 7);
        let over = vec![7_u8; usize::try_from(room + 1).unwrap()];
        assert_eq!(refused(store(db, ours, named(&names[6]), file_name("big.bin"), Bytes::from(over)).await), (StatusCode::UNPROCESSABLE_ENTITY, "files_too_large"));
        let fits = vec![7_u8; usize::try_from(room).unwrap()];
        store(db, ours, named(&names[6]), file_name("big.bin"), Bytes::from(fits)).await.unwrap();
        let total: i64 = files::list(db, ours).await.unwrap().iter().map(|file| file.size_bytes).sum();
        assert_eq!(u64::try_from(total).unwrap(), TOTAL_MAX_BYTES);
        database.drop().await;
    }
}
