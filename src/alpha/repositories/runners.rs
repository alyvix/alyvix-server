// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The registry of the runners: the hash of the enrolment token and the fingerprint of the
//! client certificate, by which a runner is known at every connection. The orchestrator makes
//! and changes the rows from `runners.json` (`crate::alpha::runs::declared`).

use anyhow::Result;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ActiveValue, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use sha2::{Digest, Sha256};

use crate::alpha::entities::runners::{ActiveModel, Column, Entity, Model};
use crate::pki::RunnerCertificate;

/// A runner of `runners.json` that the registry does not have yet.
pub struct NewRunner<'a> {
    pub name: &'a str,
    pub tenant_id: i32,
    pub location: &'a str,
    pub slots: i32,
    pub token_sha256: &'a [u8],
}

/// What may change of a runner after its creation. Not its tenant: the code of a run can read
/// the key of the runner, so a key never passes from one tenant to another.
pub struct Change<'a> {
    pub location: &'a str,
    pub slots: i32,
}

pub fn token_sha256(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn expiry(certificate: &RunnerCertificate) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(certificate.not_after.unix_timestamp(), 0)
}

/// Stores a declared runner, whose token was not used yet.
pub async fn declare(db: &impl ConnectionTrait, new: NewRunner<'_>) -> Result<Model, DbErr> {
    ActiveModel {
        name: ActiveValue::Set(new.name.to_owned()),
        tenant_id: ActiveValue::Set(new.tenant_id),
        location: ActiveValue::Set(new.location.to_owned()),
        slots: ActiveValue::Set(new.slots),
        enrolment_token_sha256: ActiveValue::Set(Some(new.token_sha256.to_vec())),
        ..Default::default()
    }
    .insert(db)
    .await
}

/// Every runner, revoked ones too, by name.
pub async fn list(db: &impl ConnectionTrait) -> Result<Vec<Model>, DbErr> {
    Entity::find().order_by_asc(Column::Name).all(db).await
}

pub async fn by_id(db: &impl ConnectionTrait, runner_id: i64) -> Result<Option<Model>, DbErr> {
    Entity::find_by_id(runner_id).one(db).await
}

/// The runner with this name, which is unique in the registry.
pub async fn id_by_name(db: &impl ConnectionTrait, name: &str) -> Result<Option<i64>, DbErr> {
    Entity::find().filter(Column::Name.eq(name)).select_only().column(Column::Id).into_tuple().one(db).await
}

/// The location and the capabilities of every runner of the tenant, connected or not, not revoked. The capabilities are the ones that the
/// runner said the last time it connected.
pub async fn of_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Vec<(String, Vec<String>)>, DbErr> {
    Entity::find()
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::RevokedAt.is_null())
        .select_only()
        .columns([Column::Location, Column::Capabilities])
        .into_tuple()
        .all(db)
        .await
}

/// Changes the location and the slots of a runner. Its open connections keep what
/// they had: the caller closes them. `None`: no such runner, or it is revoked.
pub async fn change(db: &impl ConnectionTrait, runner_id: i64, change: Change<'_>) -> Result<Option<Model>, DbErr> {
    let changed = Entity::update_many()
        .col_expr(Column::Location, Expr::value(change.location))
        .col_expr(Column::Slots, Expr::value(change.slots))
        .filter(Column::Id.eq(runner_id))
        .filter(Column::RevokedAt.is_null())
        .exec_with_returning(db)
        .await?;
    Ok(changed.into_iter().next())
}

/// A new token for a runner: `runners.json` declares another hash for it. The token is not used,
/// and a revocation is taken away: a new token is the word of the administrator that the runner
/// may enrol again. The certificate keeps working until the runner enrols with the new token.
pub async fn new_token(db: &impl ConnectionTrait, runner_id: i64, sha256: &[u8]) -> Result<bool, DbErr> {
    let stored = Entity::update_many()
        .col_expr(Column::EnrolmentTokenSha256, Expr::value(sha256.to_vec()))
        .col_expr(Column::EnrolmentUsedAt, Expr::value(None::<DateTime<Utc>>))
        .col_expr(Column::RevokedAt, Expr::value(None::<DateTime<Utc>>))
        .filter(Column::Id.eq(runner_id))
        .exec(db)
        .await?;
    Ok(stored.rows_affected > 0)
}

/// Takes the revocation away from a runner that has a certificate: it was only left out of
/// `runners.json` for a while. `false`: no such runner, or it has no certificate.
pub async fn restore(db: &impl ConnectionTrait, runner_id: i64) -> Result<bool, DbErr> {
    let restored = Entity::update_many()
        .col_expr(Column::RevokedAt, Expr::value(None::<DateTime<Utc>>))
        .filter(Column::Id.eq(runner_id))
        .filter(Column::CertificateSha256.is_not_null())
        .exec(db)
        .await?;
    Ok(restored.rows_affected > 0)
}

/// Uses up the token of the runner `name` of the tenant, and stores the certificate that `sign`
/// makes for it. `None`: the runner has another token, or it was used, or the runner is revoked
/// or of another tenant. The token is used up before the certificate is made, so it works once
/// whatever happens after.
pub async fn enrol(
    db: &impl ConnectionTrait,
    name: &str,
    tenant_id: i32,
    token: &str,
    sign: impl FnOnce(i64) -> Result<RunnerCertificate>,
) -> Result<Option<(Model, RunnerCertificate)>> {
    let used = Entity::update_many()
        .col_expr(Column::EnrolmentUsedAt, Expr::current_timestamp())
        .filter(Column::Name.eq(name))
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::EnrolmentTokenSha256.eq(token_sha256(token).to_vec()))
        .filter(Column::EnrolmentUsedAt.is_null())
        .filter(Column::RevokedAt.is_null())
        .exec_with_returning(db)
        .await?;
    let Some(runner) = used.into_iter().next() else {
        return Ok(None);
    };
    let certificate = sign(runner.id)?;
    let mut stored: ActiveModel = runner.into();
    stored.certificate_sha256 = ActiveValue::Set(Some(certificate.sha256.to_vec()));
    stored.certificate_expires_at = ActiveValue::Set(expiry(&certificate));
    stored.next_certificate_sha256 = ActiveValue::Set(None);
    stored.next_certificate_expires_at = ActiveValue::Set(None);
    Ok(Some((stored.update(db).await?, certificate)))
}

/// The runner of a client certificate. `None`: no runner has this certificate, or it is revoked.
/// A renewed certificate takes the place of the old one the first time it is seen here.
pub async fn with_certificate(db: &impl ConnectionTrait, sha256: &[u8]) -> Result<Option<Model>, DbErr> {
    let now = Utc::now();
    let current = Condition::all().add(Column::CertificateSha256.eq(sha256)).add(Column::CertificateExpiresAt.gt(now));
    let next = Condition::all().add(Column::NextCertificateSha256.eq(sha256)).add(Column::NextCertificateExpiresAt.gt(now));
    let found = Entity::find().filter(Column::RevokedAt.is_null()).filter(Condition::any().add(current).add(next)).one(db).await?;
    let Some(runner) = found else {
        return Ok(None);
    };
    if runner.next_certificate_sha256.as_deref() != Some(sha256) {
        return Ok(Some(runner));
    }
    let expires_at = runner.next_certificate_expires_at;
    let mut promoted: ActiveModel = runner.into();
    promoted.certificate_sha256 = ActiveValue::Set(Some(sha256.to_vec()));
    promoted.certificate_expires_at = ActiveValue::Set(expires_at);
    promoted.next_certificate_sha256 = ActiveValue::Set(None);
    promoted.next_certificate_expires_at = ActiveValue::Set(None);
    promoted.update(db).await.map(Some)
}

/// Stores a renewed certificate next to the one in use, which keeps working until the runner
/// connects with the new one: an answer that got lost does not lock the runner out. `false`: the
/// runner was revoked, and nothing is stored.
pub async fn renew(db: &impl ConnectionTrait, runner_id: i64, certificate: &RunnerCertificate) -> Result<bool, DbErr> {
    let stored = Entity::update_many()
        .col_expr(Column::NextCertificateSha256, Expr::value(certificate.sha256.to_vec()))
        .col_expr(Column::NextCertificateExpiresAt, Expr::value(expiry(certificate)))
        .filter(Column::Id.eq(runner_id))
        .filter(Column::RevokedAt.is_null())
        .exec(db)
        .await?;
    Ok(stored.rows_affected > 0)
}

/// What a runner said of itself in its first message, and when.
pub async fn seen(
    db: &impl ConnectionTrait,
    runner_id: i64,
    executable_version: &str,
    runtime_version: Option<&str>,
    capabilities: &[String],
    browser_sandbox: Option<bool>,
) -> Result<(), DbErr> {
    Entity::update_many()
        .col_expr(Column::ExecutableVersion, Expr::value(executable_version))
        .col_expr(Column::RuntimeVersion, Expr::value(runtime_version.map(str::to_owned)))
        .col_expr(Column::Capabilities, Expr::value(capabilities.to_vec()))
        .col_expr(Column::BrowserSandbox, Expr::value(browser_sandbox))
        .col_expr(Column::LastSeenAt, Expr::current_timestamp())
        .filter(Column::Id.eq(runner_id))
        .exec(db)
        .await?;
    Ok(())
}

/// Revokes a runner that `runners.json` does not declare any more: its token and its certificate
/// stop working, and the certificate is kept, so that the runner comes back with it when it is
/// declared again. `false`: no such runner, or it was revoked before. The connections that are
/// open are closed by the caller.
pub async fn revoke(db: &impl ConnectionTrait, runner_id: i64) -> Result<bool, DbErr> {
    let revoked = Entity::update_many()
        .col_expr(Column::RevokedAt, Expr::current_timestamp())
        .filter(Column::Id.eq(runner_id))
        .filter(Column::RevokedAt.is_null())
        .exec(db)
        .await?;
    Ok(revoked.rows_affected > 0)
}

/// Revokes a runner, forgets its certificates and uses up its token: it comes back only with a
/// new token in `runners.json`. A runner that was revoked before keeps the time of its first
/// revocation. `false`: no such runner. The connections that are open are closed by the caller.
pub async fn retire(db: &impl ConnectionTrait, runner_id: i64) -> Result<bool, DbErr> {
    let retired = Entity::update_many()
        .col_expr(Column::RevokedAt, Expr::cust("coalesce(revoked_at, now())"))
        .col_expr(Column::EnrolmentUsedAt, Expr::cust("coalesce(enrolment_used_at, now())"))
        .col_expr(Column::CertificateSha256, Expr::value(None::<Vec<u8>>))
        .col_expr(Column::CertificateExpiresAt, Expr::value(None::<DateTime<Utc>>))
        .col_expr(Column::NextCertificateSha256, Expr::value(None::<Vec<u8>>))
        .col_expr(Column::NextCertificateExpiresAt, Expr::value(None::<DateTime<Utc>>))
        .filter(Column::Id.eq(runner_id))
        .exec(db)
        .await?;
    Ok(retired.rows_affected > 0)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::pki::{InternalCa, runner_request};

    async fn tenant(db: &impl ConnectionTrait, name: &str) -> i32 {
        crate::entities::tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id
    }

    /// A declared runner of the tests, whose token is its name.
    pub async fn declared(db: &impl ConnectionTrait, name: &str, tenant_id: i32, location: &str, slots: i32) -> Model {
        declare(db, NewRunner { name, tenant_id, location, slots, token_sha256: &token_sha256(name) }).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_token_enrols_once_and_the_certificate_is_known_until_the_runner_is_revoked() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others) = (tenant(db, "ours").await, tenant(db, "others").await);
        let ca = InternalCa::for_tests();
        let (_, request) = runner_request().unwrap();
        let sign = |id: i64| ca.sign_runner(&request, id);

        let created = declared(db, "rome-1", ours, "default", 2).await;
        assert_eq!((created.slots, created.location.as_str(), created.certificate_sha256.as_ref()), (2, "default", None));

        assert!(enrol(db, "rome-1", ours, "not the token", sign).await.unwrap().is_none());
        // The token of the row, with another name or another tenant, does not enrol.
        assert!(enrol(db, "rome-2", ours, "rome-1", sign).await.unwrap().is_none());
        assert!(enrol(db, "rome-1", others, "rome-1", sign).await.unwrap().is_none());
        let (runner, certificate) = enrol(db, "rome-1", ours, "rome-1", sign).await.unwrap().unwrap();
        assert_eq!((runner.id, runner.certificate_sha256.as_deref()), (created.id, Some(certificate.sha256.as_slice())));
        // The token works once.
        assert!(enrol(db, "rome-1", ours, "rome-1", sign).await.unwrap().is_none());

        assert_eq!(with_certificate(db, &certificate.sha256).await.unwrap().unwrap().id, created.id);
        assert!(with_certificate(db, &[7; 32]).await.unwrap().is_none());

        // A renewed certificate and the old one both work, until the new one is used.
        let renewed = sign(created.id).unwrap();
        assert!(renew(db, created.id, &renewed).await.unwrap());
        assert!(with_certificate(db, &certificate.sha256).await.unwrap().is_some());
        let promoted = with_certificate(db, &renewed.sha256).await.unwrap().unwrap();
        assert_eq!((promoted.certificate_sha256.as_deref(), promoted.next_certificate_sha256), (Some(renewed.sha256.as_slice()), None));
        assert!(with_certificate(db, &certificate.sha256).await.unwrap().is_none());

        seen(db, created.id, "2.9.1", Some("0.1.0"), &["browser".to_owned()], Some(false)).await.unwrap();
        let known = with_certificate(db, &renewed.sha256).await.unwrap().unwrap();
        assert_eq!((known.executable_version.as_deref(), known.capabilities.as_slice(), known.browser_sandbox), (Some("2.9.1"), ["browser".to_owned()].as_slice(), Some(false)));
        assert!(known.last_seen_at.is_some());

        assert!(revoke(db, created.id).await.unwrap());
        assert!(!revoke(db, created.id).await.unwrap());
        assert!(with_certificate(db, &renewed.sha256).await.unwrap().is_none());
        assert!(!renew(db, created.id, &renewed).await.unwrap());
        // Declared again, it comes back with its certificate.
        assert!(restore(db, created.id).await.unwrap());
        assert!(with_certificate(db, &renewed.sha256).await.unwrap().is_some());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_token_of_a_revoked_runner_does_not_enrol_and_a_new_token_brings_it_back() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant = tenant(db, "ours").await;
        let ca = InternalCa::for_tests();
        let (_, request) = runner_request().unwrap();
        let sign = |id: i64| ca.sign_runner(&request, id);

        let gone = declared(db, "gone", tenant, "default", 1).await;
        revoke(db, gone.id).await.unwrap();
        assert!(enrol(db, "gone", tenant, "gone", sign).await.unwrap().is_none());
        // Without a certificate there is nothing to come back with.
        assert!(!restore(db, gone.id).await.unwrap());

        // A request that cannot be signed still uses the token up.
        declared(db, "bad", tenant, "default", 1).await;
        assert!(enrol(db, "bad", tenant, "bad", |id| ca.sign_runner("not a request", id)).await.is_err());
        assert!(enrol(db, "bad", tenant, "bad", sign).await.unwrap().is_none());

        // A runner that is retired forgets its certificate and its token, and only a new token
        // brings it back. Its certificate keeps working until it enrols with the new one.
        let lost = declared(db, "lost", tenant, "default", 1).await;
        let (_, certificate) = enrol(db, "lost", tenant, "lost", sign).await.unwrap().unwrap();
        assert!(new_token(db, lost.id, &token_sha256("second")).await.unwrap());
        let stored = by_id(db, lost.id).await.unwrap().unwrap();
        assert_eq!((stored.enrolment_used_at, stored.enrolment_token_sha256), (None, Some(token_sha256("second").to_vec())));
        assert!(with_certificate(db, &certificate.sha256).await.unwrap().is_some());
        assert!(enrol(db, "lost", tenant, "lost", sign).await.unwrap().is_none());
        let (_, enrolled_again) = enrol(db, "lost", tenant, "second", sign).await.unwrap().unwrap();
        assert!(with_certificate(db, &certificate.sha256).await.unwrap().is_none());

        assert!(retire(db, lost.id).await.unwrap());
        let retired = by_id(db, lost.id).await.unwrap().unwrap();
        assert!(retired.revoked_at.is_some() && retired.enrolment_used_at.is_some() && retired.certificate_sha256.is_none());
        assert!(with_certificate(db, &enrolled_again.sha256).await.unwrap().is_none());
        assert!(!restore(db, lost.id).await.unwrap());
        // Sent again, it keeps the time of the first revocation.
        assert!(retire(db, lost.id).await.unwrap());
        assert_eq!(by_id(db, lost.id).await.unwrap().unwrap().revoked_at, retired.revoked_at);
        assert!(!retire(db, i64::MAX).await.unwrap());
        assert!(new_token(db, lost.id, &token_sha256("third")).await.unwrap());
        assert!(enrol(db, "lost", tenant, "third", sign).await.unwrap().is_some());

        let changed = change(db, lost.id, Change { location: "rome", slots: 4 }).await.unwrap().unwrap();
        assert_eq!((changed.tenant_id, changed.location.as_str(), changed.slots), (tenant, "rome", 4));
        let names: Vec<String> = list(db).await.unwrap().into_iter().map(|runner| runner.name).collect();
        assert_eq!(names, ["bad", "gone", "lost"]);
        // Nothing changes a revoked runner.
        assert!(change(db, gone.id, Change { location: "oslo", slots: 1 }).await.unwrap().is_none());
        assert_eq!(by_id(db, gone.id).await.unwrap().unwrap().location, "default");
        assert!(by_id(db, i64::MAX).await.unwrap().is_none());
        database.drop().await;
    }
}
