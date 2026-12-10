// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Database access of the new test cases: the partitioned tables of the runs, read and written
//! with plain SQL and bound parameters, the registry of the runners, the schedules, the test
//! cases with their revisions and leases, the personal access tokens, and the parameters, the
//! files and the allow list of the packages of a tenant.

// The compiler says when the code that stores a run asks for a partition: this line goes away then.
#![cfg_attr(not(test), expect(dead_code, reason = "the code that stores a run is not written yet"))]

pub mod files;
pub mod packages;
pub mod parameters;
pub mod partitions;
pub mod runners;
pub mod runs;
pub mod schedules;
pub mod testcases;
pub mod tokens;
