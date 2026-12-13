// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The new test cases: graphs that run headless, with no desktop and no agent.
//!
//! Everything here is behind the switch `alpha.enabled` of `config.json` (default `false`). With
//! the switch off no route, job or table of this module exists, and the server works as before.
//! The folders mirror the ones of the crate: routes in `api`, JSON bodies in `schemas`, tables in
//! `entities` and `repositories`. `runs` starts the process of a run, and `session` is the
//! protocol spoken with it. `scheduler` decides when a run starts. `runner` is the third role of
//! the executable: a place outside the server that executes runs. `packages` reads
//! `requirements.txt` of a test case against the allow list of its tenant, and `tenant_secrets`
//! keeps the secrets of a tenant in the secrets store of the orchestrator. `publication` is what a
//! stored run sends to the NATS and OpenTelemetry channels of its tenant, and `retention` deletes
//! the runs, the pictures and the leases that the cleaner lets go. `report_file` writes a stored
//! run back as a report file, and `run_requests` remembers where each "run now" is.

pub mod api;
pub mod capabilities;
pub mod db;
pub mod entities;
pub mod ingest;
pub mod packages;
pub mod publication;
pub mod report_file;
pub mod repositories;
pub mod retention;
pub mod run_requests;
// A runner starts the process of a run, which is written for Windows and for Linux.
#[cfg(any(windows, target_os = "linux"))]
pub mod runner;
pub mod runs;
pub mod scheduler;
pub mod schemas;
pub mod session;
pub mod tenant_secrets;
