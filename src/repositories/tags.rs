// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::sea_query::{OnConflict, Query};
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect};

use crate::entities::{tags, tags_testcases};

fn links(testcase_id: i32, tag_ids: &[i32]) -> impl Iterator<Item = tags_testcases::ActiveModel> + '_ {
    tag_ids.iter().map(move |tag_id| tags_testcases::ActiveModel {
        tag_id: ActiveValue::Set(*tag_id),
        testcase_id: ActiveValue::Set(testcase_id),
        ..Default::default()
    })
}

/// The ids of `tag_ids` that are tags of the tenant: a test case is never linked to the tag of
/// another tenant, which the end of that link could delete.
pub async fn of_tenant(db: &impl ConnectionTrait, tenant_id: i32, tag_ids: &[i32]) -> Result<Vec<i32>, DbErr> {
    if tag_ids.is_empty() {
        return Ok(Vec::new());
    }
    tags::Entity::find()
        .select_only()
        .column(tags::Column::Id)
        .filter(tags::Column::TenantId.eq(tenant_id))
        .filter(tags::Column::Id.is_in(tag_ids.iter().copied()))
        .into_tuple()
        .all(db)
        .await
}

pub async fn add_links(db: &impl ConnectionTrait, testcase_id: i32, tag_ids: &[i32]) -> Result<(), DbErr> {
    if !tag_ids.is_empty() {
        tags_testcases::Entity::insert_many(links(testcase_id, tag_ids))
            .exec_without_returning(db)
            .await?;
    }
    Ok(())
}

/// Link exactly `tag_ids` to the test case; the unlinked tags left without test cases are deleted.
pub async fn replace_links(db: &impl ConnectionTrait, testcase_id: i32, tag_ids: &[i32]) -> Result<(), DbErr> {
    let removed = tags_testcases::Entity::delete_many()
        .filter(tags_testcases::Column::TestcaseId.eq(testcase_id))
        .filter(tags_testcases::Column::TagId.is_not_in(tag_ids.iter().copied()))
        .exec_with_returning(db)
        .await?;
    if !tag_ids.is_empty() {
        tags_testcases::Entity::insert_many(links(testcase_id, tag_ids))
            .on_conflict(
                OnConflict::columns([tags_testcases::Column::TagId, tags_testcases::Column::TestcaseId])
                    .do_nothing()
                    .to_owned(),
            )
            .exec_without_returning(db)
            .await?;
    }
    delete_orphans(db, removed.into_iter().map(|link| link.tag_id).collect()).await
}

pub async fn delete_links(db: &impl ConnectionTrait, testcase_id: i32) -> Result<(), DbErr> {
    let removed = tags_testcases::Entity::delete_many()
        .filter(tags_testcases::Column::TestcaseId.eq(testcase_id))
        .exec_with_returning(db)
        .await?;
    delete_orphans(db, removed.into_iter().map(|link| link.tag_id).collect()).await
}

async fn delete_orphans(db: &impl ConnectionTrait, tag_ids: Vec<i32>) -> Result<(), DbErr> {
    if tag_ids.is_empty() {
        return Ok(());
    }
    let still_linked = Query::select()
        .column(tags_testcases::Column::TagId)
        .from(tags_testcases::Entity)
        .and_where(tags_testcases::Column::TagId.is_in(tag_ids.iter().copied()))
        .to_owned();
    tags::Entity::delete_many()
        .filter(tags::Column::Id.is_in(tag_ids))
        .filter(tags::Column::Id.not_in_subquery(still_linked))
        .exec(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait, ActiveValue};

    use super::of_tenant;
    use crate::alpha::db::testing::TestDatabase;
    use crate::entities::{tags, tenants};

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn only_the_tags_of_the_tenant_are_kept() {
        let database = TestDatabase::create().await;
        let db = &database.db;
        let mut tenant_ids = Vec::new();
        let mut tag_ids = Vec::new();
        for name in ["ours", "others"] {
            let tenant = tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id;
            let tag = tags::ActiveModel { name: ActiveValue::Set(format!("tag_{name}")), tenant_id: ActiveValue::Set(tenant), ..Default::default() };
            tenant_ids.push(tenant);
            tag_ids.push(tag.insert(db).await.unwrap().id);
        }
        let asked = [tag_ids[0], tag_ids[1], i32::MAX];
        assert_eq!(of_tenant(db, tenant_ids[0], &asked).await.unwrap(), [tag_ids[0]]);
        assert_eq!(of_tenant(db, tenant_ids[1], &asked).await.unwrap(), [tag_ids[1]]);
        assert!(of_tenant(db, tenant_ids[0], &[]).await.unwrap().is_empty());
        database.drop().await;
    }
}
