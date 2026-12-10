// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/super-admin/tenants/{tenant_id}/packages`: the allow list of the Python packages that the
//! code nodes of the test cases of a tenant may use, for administrators only. A test case that
//! asks for a package outside the list, or for another version, is refused when it is saved and
//! when it runs.

use axum::Json;
use axum::extract::State;
use sea_orm::{DatabaseConnection, EntityTrait};
use serde::Deserialize;

use super::error::{ApiError, ApiResult};
use crate::alpha::repositories::packages;
use crate::alpha::schemas::{ErrorBody, PackageBody, PackageList, PackagesBody};
use crate::api::extract::{RequireAdmin, ValidJson, ValidPath};
use crate::entities::tenants;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct TenantPath {
    tenant_id: i32,
}

async fn read(db: &DatabaseConnection, tenant_id: i32) -> ApiResult<PackageList> {
    tenants::Entity::find_by_id(tenant_id).one(db).await?.ok_or_else(ApiError::not_found)?;
    let rows = packages::of_tenant(db, tenant_id).await?;
    Ok(PackageList { packages: rows.into_iter().map(Into::into).collect() })
}

async fn replace(db: &DatabaseConnection, tenant_id: i32, body: PackagesBody) -> ApiResult<PackageList> {
    tenants::Entity::find_by_id(tenant_id).one(db).await?.ok_or_else(ApiError::not_found)?;
    let allowed = body.packages.into_inner().into_iter().map(PackageBody::into_allowed).collect();
    let rows = packages::replace(db, tenant_id, allowed).await?;
    Ok(PackageList { packages: rows.into_iter().map(Into::into).collect() })
}

#[utoipa::path(
    get, path = "/super-admin/tenants/{tenant_id}/packages", tag = "packages", summary = "The allow list of the Python packages of a tenant",
    params(("tenant_id" = i32, Path)),
    responses((status = 200, body = PackageList), (status = 401, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn list_packages(_: RequireAdmin, ValidPath(path): ValidPath<TenantPath>, State(state): State<AppState>) -> ApiResult<Json<PackageList>> {
    Ok(Json(read(&state.db, path.tenant_id).await?))
}

#[utoipa::path(
    put, path = "/super-admin/tenants/{tenant_id}/packages", tag = "packages", summary = "Replace the allow list of the Python packages of a tenant",
    description = "The test cases that are stored stay as they are; a run whose packages are no longer in the list fails with `package_not_allowed`.",
    params(("tenant_id" = i32, Path)),
    request_body = PackagesBody,
    responses((status = 200, body = PackageList), (status = 401, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn replace_packages(_: RequireAdmin, ValidPath(path): ValidPath<TenantPath>, State(state): State<AppState>, ValidJson(body): ValidJson<PackagesBody>) -> ApiResult<Json<PackageList>> {
    Ok(Json(replace(&state.db, path.tenant_id, body).await?))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use sea_orm::{ActiveModelTrait, ActiveValue};
    use serde_json::{Value, json};

    use super::*;
    use crate::alpha::db::testing::TestDatabase;

    fn body(value: Value) -> PackagesBody {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_allow_list_of_a_tenant_is_replaced_whole_and_only_for_it() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant = |name: &str| tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db);
        let (ours, others) = (tenant("ours").await.unwrap().id, tenant("others").await.unwrap().id);
        let digest = "ab".repeat(32);

        let list = replace(db, ours, body(json!({"packages": [{"name": "Ruamel_Yaml", "version": "0.18.6", "sha256": digest}, {"name": "requests", "version": "2.32.0", "sha256": digest}]}))).await.unwrap();
        let names: Vec<(&str, &str)> = list.packages.iter().map(|package| (package.name.as_str(), package.version.as_str())).collect();
        assert_eq!(names, [("requests", "2.32.0"), ("ruamel-yaml", "0.18.6")]);
        assert_eq!(list.packages[0].sha256, digest);
        replace(db, others, body(json!({"packages": [{"name": "numpy", "version": "2.0.0", "sha256": digest}]}))).await.unwrap();

        // A new list takes the place of the old one; the list of the other tenant stays.
        let list = replace(db, ours, body(json!({"packages": [{"name": "requests", "version": "2.31.0", "sha256": digest}]}))).await.unwrap();
        assert_eq!(list.packages.len(), 1);
        assert_eq!(read(db, ours).await.unwrap().packages[0].version, "2.31.0");
        assert_eq!(read(db, others).await.unwrap().packages[0].name, "numpy");
        assert!(replace(db, ours, body(json!({"packages": []}))).await.unwrap().packages.is_empty());
        assert_eq!(read(db, others).await.unwrap().packages.len(), 1);

        for result in [read(db, i32::MAX).await, replace(db, i32::MAX, body(json!({"packages": []}))).await] {
            assert_eq!(result.unwrap_err().status, StatusCode::NOT_FOUND);
        }
        database.drop().await;
    }
}
