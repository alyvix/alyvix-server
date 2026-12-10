// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! v6: v5 plus the sessions with their password and the screenshot of a session.

use axum::Router;

use super::v5;
use crate::api::{admin, sessions};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    v5::router()
        .merge(admin::sessions_with_password_router())
        .merge(sessions::screenshot_router())
}
