// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The registry of the runners: the one-time token of the enrolment and the fingerprint of the
//! client certificate, by which a runner is known at every connection.

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ActiveValue, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use sha2::{Digest, Sha256};

use crate::alpha::entities::runners::{ActiveModel, Column, Entity, Model};
use crate::pki::RunnerCertificate;
use crate::platform::identity::hex;
use crate::secrets::SecretString;

/// How long an enrolment token can be used.
const ENROLMENT_HOURS: i64 = 1;

pub struct NewRunner<'a> {
    pub name: &'a str,
    /// `None`: the shared pool.
    pub tenant_id: Option<i32>,
    pub location: &'a str,
    pub slots: i32,
    pub created_by: Option<&'a str>,
}

/// What an administrator may change of a runner after its creation.
pub struct Change<'a> {
    /// `None`: the shared pool.
    pub tenant_id: Option<i32>,
    pub location: &'a str,
    pub slots: i32,
}

fn token_sha256(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// A new one-time enrolment token, its hash, and the end of its life.
fn enrolment_token() -> (SecretString, Vec<u8>, DateTime<Utc>) {
    let mut random = [0_u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut random);
    let token = SecretString::new(hex(&random));
    let sha256 = token_sha256(token.expose());
    (token, sha256, Utc::now() + Duration::hours(ENROLMENT_HOURS))
}

fn expiry(certificate: &RunnerCertificate) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(certificate.not_after.unix_timestamp(), 0)
}

/// Stores a new runner. The enrolment token is returned to be shown once: only its hash is kept.
pub async fn create(db: &impl ConnectionTrait, new: NewRunner<'_>) -> Result<(Model, SecretString), DbErr> {
    let (token, sha256, expires_at) = enrolment_token();
    let runner = ActiveModel {
        name: ActiveValue::Set(new.name.to_owned()),
        tenant_id: ActiveValue::Set(new.tenant_id),
        location: ActiveValue::Set(new.location.to_owned()),
        slots: ActiveValue::Set(new.slots),
        enrolment_token_sha256: ActiveValue::Set(Some(sha256)),
        enrolment_expires_at: ActiveValue::Set(Some(expires_at)),
        created_by: ActiveValue::Set(new.created_by.map(str::to_owned)),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok((runner, token))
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

/// The location and the capabilities of every runner that the tenant may use: its own and the
/// ones of the shared pool, connected or not, not revoked. The capabilities are the ones that the
/// runner said the last time it connected.
pub async fn of_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Vec<(String, Vec<String>)>, DbErr> {
    Entity::find()
        .filter(Condition::any().add(Column::TenantId.eq(tenant_id)).add(Column::TenantId.is_null()))
        .filter(Column::RevokedAt.is_null())
        .select_only()
        .columns([Column::Location, Column::Capabilities])
        .into_tuple()
        .all(db)
        .await
}

/// Changes the tenant, the location and the slots of a runner. Its open connections keep what
/// they had: the caller closes them. `None`: no such runner, or it is revoked.
pub async fn change(db: &impl ConnectionTrait, runner_id: i64, change: Change<'_>) -> Result<Option<Model>, DbErr> {
    let changed = Entity::update_many()
        .col_expr(Column::TenantId, Expr::value(change.tenant_id))
        .col_expr(Column::Location, Expr::value(change.location))
        .col_expr(Column::Slots, Expr::value(change.slots))
        .filter(Column::Id.eq(runner_id))
        .filter(Column::RevokedAt.is_null())
        .exec_with_returning(db)
        .await?;
    Ok(changed.into_iter().next())
}

/// A new enrolment token for a runner, for example after the runner lost its state folder. The
/// token it had before stops working; its certificate keeps working until the runner enrols with
/// the new token. `None`: no such runner, or it is revoked.
pub async fn new_enrolment_token(db: &impl ConnectionTrait, runner_id: i64) -> Result<Option<(SecretString, DateTime<Utc>)>, DbErr> {
    let (token, sha256, expires_at) = enrolment_token();
    let stored = Entity::update_many()
        .col_expr(Column::EnrolmentTokenSha256, Expr::value(sha256))
        .col_expr(Column::EnrolmentExpiresAt, Expr::value(expires_at))
        .col_expr(Column::EnrolmentUsedAt, Expr::value(None::<DateTime<Utc>>))
        .filter(Column::Id.eq(runner_id))
        .filter(Column::RevokedAt.is_null())
        .exec(db)
        .await?;
    Ok((stored.rows_affected > 0).then_some((token, expires_at)))
}

/// Uses up an enrolment token and stores the certificate that `sign` makes for the runner.
/// `None`: the token is unknown, used, expired, or of a revoked runner. The token is used up
/// before the certificate is made, so it works once whatever happens after.
pub async fn enrol(
    db: &impl ConnectionTrait,
    token: &str,
    sign: impl FnOnce(i64) -> Result<RunnerCertificate>,
) -> Result<Option<(Model, RunnerCertificate)>> {
    let used = Entity::update_many()
        .col_expr(Column::EnrolmentUsedAt, Expr::current_timestamp())
        .filter(Column::EnrolmentTokenSha256.eq(token_sha256(token)))
        .filter(Column::EnrolmentUsedAt.is_null())
        .filter(Column::EnrolmentExpiresAt.gt(Utc::now()))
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
) -> Result<(), DbErr> {
    Entity::update_many()
        .col_expr(Column::ExecutableVersion, Expr::value(executable_version))
        .col_expr(Column::RuntimeVersion, Expr::value(runtime_version.map(str::to_owned)))
        .col_expr(Column::Capabilities, Expr::value(capabilities.to_vec()))
        .col_expr(Column::LastSeenAt, Expr::current_timestamp())
        .filter(Column::Id.eq(runner_id))
        .exec(db)
        .await?;
    Ok(())
}

/// Revokes a runner: no token and no certificate of it works from now on. `false`: no such
/// runner, or it was revoked before. The connections that are open are closed by the caller.
pub async fn revoke(db: &impl ConnectionTrait, runner_id: i64) -> Result<bool, DbErr> {
    let revoked = Entity::update_many()
        .col_expr(Column::RevokedAt, Expr::current_timestamp())
        .filter(Column::Id.eq(runner_id))
        .filter(Column::RevokedAt.is_null())
        .exec(db)
        .await?;
    Ok(revoked.rows_affected > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::pki::{InternalCa, runner_request};

    fn new(name: &str) -> NewRunner<'_> {
        NewRunner { name, tenant_id: None, location: "default", slots: 2, created_by: Some("admin") }
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_token_enrols_once_and_the_certificate_is_known_until_the_runner_is_revoked() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let ca = InternalCa::for_tests();
        let (_, request) = runner_request().unwrap();
        let sign = |id: i64| ca.sign_runner(&request, id);

        let (created, token) = create(db, new("rome-1")).await.unwrap();
        assert_eq!((created.slots, created.location.as_str(), created.certificate_sha256.as_ref()), (2, "default", None));
        assert_ne!(created.enrolment_token_sha256.as_deref(), Some(token.expose().as_bytes()));

        assert!(enrol(db, "not the token", sign).await.unwrap().is_none());
        let (runner, certificate) = enrol(db, token.expose(), sign).await.unwrap().unwrap();
        assert_eq!((runner.id, runner.certificate_sha256.as_deref()), (created.id, Some(certificate.sha256.as_slice())));
        // The token works once.
        assert!(enrol(db, token.expose(), sign).await.unwrap().is_none());

        assert_eq!(with_certificate(db, &certificate.sha256).await.unwrap().unwrap().id, created.id);
        assert!(with_certificate(db, &[7; 32]).await.unwrap().is_none());

        // A renewed certificate and the old one both work, until the new one is used.
        let renewed = sign(created.id).unwrap();
        assert!(renew(db, created.id, &renewed).await.unwrap());
        assert!(with_certificate(db, &certificate.sha256).await.unwrap().is_some());
        let promoted = with_certificate(db, &renewed.sha256).await.unwrap().unwrap();
        assert_eq!((promoted.certificate_sha256.as_deref(), promoted.next_certificate_sha256), (Some(renewed.sha256.as_slice()), None));
        assert!(with_certificate(db, &certificate.sha256).await.unwrap().is_none());

        seen(db, created.id, "2.9.1", Some("0.1.0"), &["browser".to_owned()]).await.unwrap();
        let known = with_certificate(db, &renewed.sha256).await.unwrap().unwrap();
        assert_eq!((known.executable_version.as_deref(), known.capabilities.as_slice()), (Some("2.9.1"), ["browser".to_owned()].as_slice()));
        assert!(known.last_seen_at.is_some());

        assert!(revoke(db, created.id).await.unwrap());
        assert!(!revoke(db, created.id).await.unwrap());
        assert!(with_certificate(db, &renewed.sha256).await.unwrap().is_none());
        assert!(!renew(db, created.id, &renewed).await.unwrap());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_token_that_is_too_old_or_of_a_revoked_runner_does_not_enrol() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let ca = InternalCa::for_tests();
        let (_, request) = runner_request().unwrap();
        let sign = |id: i64| ca.sign_runner(&request, id);

        let (old, old_token) = create(db, new("old")).await.unwrap();
        let mut aged: ActiveModel = old.into();
        aged.enrolment_expires_at = ActiveValue::Set(Some(Utc::now() - Duration::seconds(1)));
        aged.update(db).await.unwrap();
        assert!(enrol(db, old_token.expose(), sign).await.unwrap().is_none());

        let (gone, gone_token) = create(db, new("gone")).await.unwrap();
        revoke(db, gone.id).await.unwrap();
        assert!(enrol(db, gone_token.expose(), sign).await.unwrap().is_none());

        // A request that cannot be signed still uses the token up.
        let (_, bad_token) = create(db, new("bad")).await.unwrap();
        assert!(enrol(db, bad_token.expose(), |id| ca.sign_runner("not a request", id)).await.is_err());
        assert!(enrol(db, bad_token.expose(), sign).await.unwrap().is_none());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_new_enrolment_token_replaces_the_old_one_and_nothing_changes_a_revoked_runner() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let ca = InternalCa::for_tests();
        let (_, request) = runner_request().unwrap();
        let sign = |id: i64| ca.sign_runner(&request, id);

        let (created, first) = create(db, new("lost")).await.unwrap();
        let (_, certificate) = enrol(db, first.expose(), sign).await.unwrap().unwrap();
        let (second, expires_at) = new_enrolment_token(db, created.id).await.unwrap().unwrap();
        assert!(second.expose() != first.expose() && expires_at > Utc::now());
        let stored = by_id(db, created.id).await.unwrap().unwrap();
        assert_eq!((stored.enrolment_used_at, stored.enrolment_token_sha256), (None, Some(token_sha256(second.expose()))));
        // The certificate in use works until the runner enrols with the new token, which works once.
        assert!(with_certificate(db, &certificate.sha256).await.unwrap().is_some());
        assert!(enrol(db, first.expose(), sign).await.unwrap().is_none());
        let (_, enrolled_again) = enrol(db, second.expose(), sign).await.unwrap().unwrap();
        assert!(with_certificate(db, &certificate.sha256).await.unwrap().is_none());
        assert!(with_certificate(db, &enrolled_again.sha256).await.unwrap().is_some());
        assert!(enrol(db, second.expose(), sign).await.unwrap().is_none());

        let tenant = crate::entities::tenants::ActiveModel { name: ActiveValue::Set("ours".to_owned()), ..Default::default() }.insert(db).await.unwrap().id;
        let changed = change(db, created.id, Change { tenant_id: Some(tenant), location: "rome", slots: 4 }).await.unwrap().unwrap();
        assert_eq!((changed.tenant_id, changed.location.as_str(), changed.slots), (Some(tenant), "rome", 4));
        // A change keeps the certificate.
        assert_eq!(changed.certificate_sha256.as_deref(), Some(enrolled_again.sha256.as_slice()));
        let shared = change(db, created.id, Change { tenant_id: None, location: "rome", slots: 4 }).await.unwrap().unwrap();
        assert_eq!(shared.tenant_id, None);

        create(db, new("alpha")).await.unwrap();
        let names: Vec<String> = list(db).await.unwrap().into_iter().map(|runner| runner.name).collect();
        assert_eq!(names, ["alpha", "lost"]);

        assert!(revoke(db, created.id).await.unwrap());
        assert!(new_enrolment_token(db, created.id).await.unwrap().is_none());
        assert!(change(db, created.id, Change { tenant_id: None, location: "oslo", slots: 1 }).await.unwrap().is_none());
        assert_eq!(by_id(db, created.id).await.unwrap().unwrap().location, "rome");
        assert!(new_enrolment_token(db, i64::MAX).await.unwrap().is_none());
        assert!(by_id(db, i64::MAX).await.unwrap().is_none());
        database.drop().await;
    }
}
