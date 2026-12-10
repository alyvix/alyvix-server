// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The served API versions, each mounted under its own prefix.
//!
//! The handlers are shared: a version only chooses which routes it exposes. v4 is the base, and
//! every later version extends the routes of the previous one.

mod v4;
mod v5;
mod v6;

use axum::Router;

use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .nest("/v4", v4::router())
        .nest("/v5", v5::router())
        .nest("/v6", v6::router())
}
