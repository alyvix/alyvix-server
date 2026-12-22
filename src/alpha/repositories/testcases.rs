// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The test cases of a tenant, their revisions and their editing leases. Every function takes the
//! tenant: a test case of another tenant, or a deleted one, is not found ([`owned`] alone finds a
//! deleted one).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, OnConflict, Query, SelectStatement};
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityName, EntityTrait, FromQueryResult, QueryFilter, QueryOrder, QuerySelect, Select, SelectModel, Selector, SqlErr,
    TransactionTrait,
};
use serde_json::Value;
use uuid::Uuid;

use crate::alpha::entities::enums::RevisionOrigin;
use crate::alpha::entities::{edit_leases, testcase_revisions, testcases};
use crate::repositories::storage;

/// The unique index of the names of the test cases of a tenant that are not deleted.
const NAME_INDEX: &str = "testcases_tenant_id_name_key";

/// A revision without its file and its graph.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct Revision {
    pub id: Uuid,
    pub testcase_id: Uuid,
    pub parent_revision_id: Option<Uuid>,
    pub logic_sha256: Vec<u8>,
    pub content_sha256: Vec<u8>,
    pub required_capabilities: Vec<String>,
    pub size_bytes: i64,
    pub origin: RevisionOrigin,
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// The content of a new revision, read from a test case file.
pub struct NewRevision {
    pub logic_sha256: [u8; 32],
    pub content_sha256: [u8; 32],
    pub archive: Vec<u8>,
    pub graph: Value,
    pub required_capabilities: Vec<String>,
    /// The text of `requirements.txt`; `None` when the test case has none.
    pub requirements: Option<String>,
}

/// What a unique key of the test cases refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Clash {
    /// The tenant has another test case with the name.
    Name,
    /// A test case with the identifier exists, maybe deleted or of another tenant.
    Id,
}

/// The unique key that refused a creation or a rename.
pub fn clash(error: &DbErr) -> Option<Clash> {
    match error.sql_err()? {
        SqlErr::UniqueConstraintViolation(message) if message.contains(NAME_INDEX) => Some(Clash::Name),
        SqlErr::UniqueConstraintViolation(_) => Some(Clash::Id),
        _ => None,
    }
}

/// The result of saving a new head.
#[derive(Debug, PartialEq, Eq)]
pub enum Saved {
    /// The head is now this revision: a new one, or the one that had the same content.
    Head(Revision),
    /// The head is not the revision that the change was based on.
    Changed,
    NotFound,
}

/// The result of taking a lease.
#[derive(Debug, PartialEq, Eq)]
pub enum Leased {
    Taken(edit_leases::Model),
    /// Another editor holds it.
    Held(edit_leases::Model),
    NotFound,
}

/// The id of the test case, when it is of the tenant and not deleted: the filter of the tables
/// that have no tenant of their own.
fn living(tenant_id: i32, testcase_id: Uuid) -> SelectStatement {
    Query::select()
        .column(testcases::Column::Id)
        // With its schema: the public schema of Alyvix 4 has a table with the same name.
        .from(testcases::Entity.table_ref())
        .and_where(testcases::Column::Id.eq(testcase_id))
        .and_where(testcases::Column::TenantId.eq(tenant_id))
        .and_where(testcases::Column::DeletedAt.is_null())
        .to_owned()
}

/// The revisions of a test case of the tenant.
fn revisions_of(tenant_id: i32, testcase_id: Uuid) -> Select<testcase_revisions::Entity> {
    testcase_revisions::Entity::find().filter(testcase_revisions::Column::TestcaseId.in_subquery(living(tenant_id, testcase_id)))
}

/// Every column of a revision but its file and its graph.
fn without_content(select: Select<testcase_revisions::Entity>) -> Selector<SelectModel<Revision>> {
    use testcase_revisions::Column;
    let columns = [Column::Id, Column::TestcaseId, Column::ParentRevisionId, Column::LogicSha256, Column::ContentSha256, Column::RequiredCapabilities, Column::SizeBytes, Column::Origin, Column::CreatedBy, Column::CreatedAt];
    select.select_only().columns(columns).into_model::<Revision>()
}

/// Whether the test case is of the tenant, deleted or not: the runs of a deleted test case stay.
pub async fn owned(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid) -> Result<bool, DbErr> {
    let found: Option<Uuid> = testcases::Entity::find_by_id(testcase_id).filter(testcases::Column::TenantId.eq(tenant_id)).select_only().column(testcases::Column::Id).into_tuple().one(db).await?;
    Ok(found.is_some())
}

/// A test case of the tenant that is not deleted.
pub async fn find(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid) -> Result<Option<testcases::Model>, DbErr> {
    testcases::Entity::find_by_id(testcase_id).filter(testcases::Column::TenantId.eq(tenant_id)).filter(testcases::Column::DeletedAt.is_null()).one(db).await
}

/// The test cases of the tenant that are not deleted, by name.
pub async fn list(db: &impl ConnectionTrait, tenant_id: i32, offset: u64, limit: u64) -> Result<Vec<testcases::Model>, DbErr> {
    testcases::Entity::find()
        .filter(testcases::Column::TenantId.eq(tenant_id))
        .filter(testcases::Column::DeletedAt.is_null())
        .order_by_asc(testcases::Column::Name)
        .order_by_asc(testcases::Column::Id)
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
}

/// The head revisions and the leases that have not ended of test cases of a list, by the id of
/// the test case: two queries for a whole page.
pub async fn heads_and_leases(db: &impl ConnectionTrait, listed: &[testcases::Model]) -> Result<(HashMap<Uuid, Revision>, HashMap<Uuid, edit_leases::Model>), DbErr> {
    let head_ids = listed.iter().filter_map(|testcase| testcase.head_revision_id);
    let heads = without_content(testcase_revisions::Entity::find().filter(testcase_revisions::Column::Id.is_in(head_ids))).all(db).await?;
    let leases = edit_leases::Entity::find()
        .filter(edit_leases::Column::TestcaseId.is_in(listed.iter().map(|testcase| testcase.id)))
        .filter(edit_leases::Column::ExpiresAt.gt(Utc::now()))
        .all(db)
        .await?;
    Ok((heads.into_iter().map(|head| (head.testcase_id, head)).collect(), leases.into_iter().map(|lease| (lease.testcase_id, lease)).collect()))
}

/// Stores a revision made in an editor, and counts its file in the storage of the tenant. Nothing
/// is read back: the database would send the file.
async fn insert_revision(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, parent_revision_id: Option<Uuid>, new: NewRevision) -> Result<Uuid, DbErr> {
    let id = Uuid::new_v4();
    let size_bytes = i64::try_from(new.archive.len()).unwrap_or(i64::MAX);
    let revision = testcase_revisions::ActiveModel {
        id: ActiveValue::Set(id),
        testcase_id: ActiveValue::Set(testcase_id),
        parent_revision_id: ActiveValue::Set(parent_revision_id),
        logic_sha256: ActiveValue::Set(new.logic_sha256.to_vec()),
        content_sha256: ActiveValue::Set(new.content_sha256.to_vec()),
        size_bytes: ActiveValue::Set(size_bytes),
        archive: ActiveValue::Set(new.archive),
        graph: ActiveValue::Set(new.graph),
        required_capabilities: ActiveValue::Set(new.required_capabilities),
        requirements: ActiveValue::Set(new.requirements),
        origin: ActiveValue::Set(RevisionOrigin::Editor),
        ..Default::default()
    };
    testcase_revisions::Entity::insert(revision).exec_without_returning(db).await?;
    storage::add(db, tenant_id, size_bytes).await?;
    Ok(id)
}

async fn set_head(db: &impl ConnectionTrait, testcase_id: Uuid, revision_id: Uuid) -> Result<(), DbErr> {
    testcases::Entity::update_many().col_expr(testcases::Column::HeadRevisionId, Expr::value(revision_id)).filter(testcases::Column::Id.eq(testcase_id)).exec(db).await?;
    Ok(())
}

/// A row that this transaction has just written.
fn written<T>(row: Option<T>) -> Result<T, DbErr> {
    row.ok_or_else(|| DbErr::RecordNotFound("a row that was just written".to_owned()))
}

/// Creates a test case of the tenant with its first revision as head, all or nothing. A name or
/// an identifier that is taken is an error that [`clash`] names.
pub async fn create(db: &DatabaseConnection, tenant_id: i32, testcase_id: Uuid, name: &str, new: NewRevision) -> Result<(testcases::Model, Revision), DbErr> {
    let transaction = db.begin().await?;
    testcases::ActiveModel { id: ActiveValue::Set(testcase_id), tenant_id: ActiveValue::Set(tenant_id), name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(&transaction).await?;
    let revision_id = insert_revision(&transaction, tenant_id, testcase_id, None, new).await?;
    set_head(&transaction, testcase_id, revision_id).await?;
    let testcase = written(find(&transaction, tenant_id, testcase_id).await?)?;
    let head = written(revision(&transaction, tenant_id, testcase_id, revision_id).await?)?;
    transaction.commit().await?;
    Ok((testcase, head))
}

/// Renames a test case of the tenant. `None`: no such test case. A name that is taken is an
/// error that [`clash`] names.
pub async fn rename(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, name: &str) -> Result<Option<testcases::Model>, DbErr> {
    let renamed = testcases::Entity::update_many()
        .col_expr(testcases::Column::Name, Expr::value(name))
        .filter(testcases::Column::Id.eq(testcase_id))
        .filter(testcases::Column::TenantId.eq(tenant_id))
        .filter(testcases::Column::DeletedAt.is_null())
        .exec_with_returning(db)
        .await?;
    Ok(renamed.into_iter().next())
}

/// Deletes a test case of the tenant softly: its revisions and its runs stay, its name is free
/// again. `false`: no such test case.
pub async fn delete(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid) -> Result<bool, DbErr> {
    let deleted = testcases::Entity::update_many()
        .col_expr(testcases::Column::DeletedAt, Expr::current_timestamp())
        .filter(testcases::Column::Id.eq(testcase_id))
        .filter(testcases::Column::TenantId.eq(tenant_id))
        .filter(testcases::Column::DeletedAt.is_null())
        .exec(db)
        .await?;
    Ok(deleted.rows_affected > 0)
}

/// The revisions of a test case of the tenant, the newest first. `None`: no such test case.
pub async fn revisions(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, offset: u64, limit: u64) -> Result<Option<Vec<Revision>>, DbErr> {
    if find(db, tenant_id, testcase_id).await?.is_none() {
        return Ok(None);
    }
    let newest_first = revisions_of(tenant_id, testcase_id).order_by_desc(testcase_revisions::Column::CreatedAt).order_by_desc(testcase_revisions::Column::Id).offset(offset).limit(limit);
    without_content(newest_first).all(db).await.map(Some)
}

/// One revision of a test case of the tenant, without its file and its graph.
pub async fn revision(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, revision_id: Uuid) -> Result<Option<Revision>, DbErr> {
    without_content(revisions_of(tenant_id, testcase_id).filter(testcase_revisions::Column::Id.eq(revision_id))).one(db).await
}

/// The test case file of a revision of a test case of the tenant.
pub async fn archive(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, revision_id: Uuid) -> Result<Option<Vec<u8>>, DbErr> {
    revisions_of(tenant_id, testcase_id).filter(testcase_revisions::Column::Id.eq(revision_id)).select_only().column(testcase_revisions::Column::Archive).into_tuple().one(db).await
}

/// The graph of a revision of a test case of the tenant: `testcase.json` and `layout.json`.
pub async fn graph(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, revision_id: Uuid) -> Result<Option<Value>, DbErr> {
    revisions_of(tenant_id, testcase_id).filter(testcase_revisions::Column::Id.eq(revision_id)).select_only().column(testcase_revisions::Column::Graph).into_tuple().one(db).await
}

/// The test case of the tenant, locked until the end of the transaction: the changes of its head
/// and of its lease are made one after the other.
async fn lock(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid) -> Result<Option<testcases::Model>, DbErr> {
    testcases::Entity::find_by_id(testcase_id).filter(testcases::Column::TenantId.eq(tenant_id)).filter(testcases::Column::DeletedAt.is_null()).lock_exclusive().one(db).await
}

/// Makes the content of `new` the head of a test case of the tenant, if its head is still the
/// revision with the content hash `based_on`. The same content as a revision that exists makes
/// that one the head again; a new content becomes a new revision on top of the head.
pub async fn save_head(db: &DatabaseConnection, tenant_id: i32, testcase_id: Uuid, based_on: &[u8; 32], new: NewRevision) -> Result<Saved, DbErr> {
    let transaction = db.begin().await?;
    let Some(testcase) = lock(&transaction, tenant_id, testcase_id).await? else {
        return Ok(Saved::NotFound);
    };
    let head = match testcase.head_revision_id {
        Some(head_id) => revision(&transaction, tenant_id, testcase_id, head_id).await?,
        None => None,
    };
    let Some(head) = head.filter(|head| head.content_sha256 == based_on) else {
        return Ok(Saved::Changed);
    };
    if head.content_sha256 == new.content_sha256 {
        return Ok(Saved::Head(head));
    }
    let same: Option<Uuid> = revisions_of(tenant_id, testcase_id)
        .filter(testcase_revisions::Column::ContentSha256.eq(new.content_sha256.to_vec()))
        .select_only()
        .column(testcase_revisions::Column::Id)
        .into_tuple()
        .one(&transaction)
        .await?;
    let revision_id = match same {
        Some(id) => id,
        None => insert_revision(&transaction, tenant_id, testcase_id, Some(head.id), new).await?,
    };
    set_head(&transaction, testcase_id, revision_id).await?;
    let saved = written(revision(&transaction, tenant_id, testcase_id, revision_id).await?)?;
    transaction.commit().await?;
    Ok(Saved::Head(saved))
}

/// The lease of a test case of the tenant, when it has not ended.
pub async fn lease(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid) -> Result<Option<edit_leases::Model>, DbErr> {
    edit_leases::Entity::find()
        .filter(edit_leases::Column::TestcaseId.in_subquery(living(tenant_id, testcase_id)))
        .filter(edit_leases::Column::ExpiresAt.gt(Utc::now()))
        .one(db)
        .await
}

/// Takes or renews the lease of a test case of the tenant until `expires_at`. The editor that
/// holds it renews it; another editor takes it only when it has ended.
pub async fn take_lease(db: &DatabaseConnection, tenant_id: i32, testcase_id: Uuid, holder: &str, client_id: &str, expires_at: DateTime<Utc>) -> Result<Leased, DbErr> {
    let transaction = db.begin().await?;
    if lock(&transaction, tenant_id, testcase_id).await?.is_none() {
        return Ok(Leased::NotFound);
    }
    if let Some(held) = lease(&transaction, tenant_id, testcase_id).await?.filter(|held| held.client_id != client_id) {
        return Ok(Leased::Held(held));
    }
    let taken = edit_leases::ActiveModel {
        testcase_id: ActiveValue::Set(testcase_id),
        holder: ActiveValue::Set(holder.to_owned()),
        client_id: ActiveValue::Set(client_id.to_owned()),
        expires_at: ActiveValue::Set(expires_at),
    };
    let replace = OnConflict::column(edit_leases::Column::TestcaseId).update_columns([edit_leases::Column::Holder, edit_leases::Column::ClientId, edit_leases::Column::ExpiresAt]).to_owned();
    let taken = edit_leases::Entity::insert(taken).on_conflict(replace).exec_with_returning(&transaction).await?;
    transaction.commit().await?;
    Ok(Leased::Taken(taken))
}

/// Ends the lease that the editor holds on a test case of the tenant; a lease of another editor
/// stays. `false`: no such test case.
pub async fn release_lease(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, client_id: &str) -> Result<bool, DbErr> {
    if find(db, tenant_id, testcase_id).await?.is_none() {
        return Ok(false);
    }
    edit_leases::Entity::delete_many()
        .filter(edit_leases::Column::TestcaseId.in_subquery(living(tenant_id, testcase_id)))
        .filter(edit_leases::Column::ClientId.eq(client_id))
        .exec(db)
        .await?;
    Ok(true)
}
