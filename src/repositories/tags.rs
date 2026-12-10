// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::sea_query::{OnConflict, Query};
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter};

use crate::entities::{tags, tags_testcases};

fn links(testcase_id: i32, tag_ids: &[i32]) -> impl Iterator<Item = tags_testcases::ActiveModel> + '_ {
    tag_ids.iter().map(move |tag_id| tags_testcases::ActiveModel {
        tag_id: ActiveValue::Set(*tag_id),
        testcase_id: ActiveValue::Set(testcase_id),
        ..Default::default()
    })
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
