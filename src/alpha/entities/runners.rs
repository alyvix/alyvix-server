// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;

/// A place outside the server that executes runs. It is known by its client certificate. The
/// orchestrator makes and changes the rows from `runners.json`.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(schema_name = "alpha", table_name = "runners")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub name: String,
    /// The only tenant that the runner serves. It never changes.
    pub tenant_id: i32,
    pub location: String,
    pub slots: i32,
    /// SHA-256 of the enrolment token, as `runners.json` declares it. The token works once.
    pub enrolment_token_sha256: Option<Vec<u8>>,
    pub enrolment_used_at: Option<DateTimeUtc>,
    /// Fingerprint of the client certificate, checked at every connection.
    pub certificate_sha256: Option<Vec<u8>>,
    pub certificate_expires_at: Option<DateTimeUtc>,
    /// A renewed certificate, until the runner connects with it.
    pub next_certificate_sha256: Option<Vec<u8>>,
    pub next_certificate_expires_at: Option<DateTimeUtc>,
    pub executable_version: Option<String>,
    pub runtime_version: Option<String>,
    pub capabilities: Vec<String>,
    /// `true`: the browser starts with its sandbox there; `false`: only without it; `None`: it
    /// does not start, or the runner has not said it yet.
    pub browser_sandbox: Option<bool>,
    pub last_seen_at: Option<DateTimeUtc>,
    pub created_by: Option<String>,
    pub created_at: DateTimeUtc,
    pub revoked_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
