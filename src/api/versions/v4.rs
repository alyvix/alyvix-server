// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! v4: the base of the served versions.

use axum::Router;

use crate::api::{admin, catalog, sessions, testcases};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(admin::router())
        .merge(sessions::router())
        .merge(testcases::router())
        .merge(catalog::router())
}
