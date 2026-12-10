// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! SeaORM entities of the static tables of the schema `alpha`, and its enum types. The seven
//! tables of the runs are partitioned and are handled in [`crate::alpha::repositories`].

// The compiler says when the first route uses an entity: this line goes away then.
#![cfg_attr(not(test), expect(dead_code, reason = "the routes that use the entities are not written yet"))]

pub mod access_tokens;
pub mod blobs;
pub mod edit_leases;
pub mod enums;
pub mod runners;
pub mod schedules;
pub mod tenant_files;
pub mod tenant_packages;
pub mod tenant_parameters;
pub mod testcase_revisions;
pub mod testcases;
