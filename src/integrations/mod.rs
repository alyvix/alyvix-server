// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Clients of the external systems (the Alyvix agents, NATS and OTLP) and the timeperiod evaluation.

pub mod agent;
pub mod core_version;
pub mod nats;
pub mod otel;
pub mod timeperiods;
