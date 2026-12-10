// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! v5: v4 plus the OpenTelemetry channels.

use axum::Router;

use super::v4;
use crate::api::admin;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    v4::router().merge(admin::otel_router())
}
