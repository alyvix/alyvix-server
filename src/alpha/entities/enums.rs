// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The enum types of the schema `alpha`. A variant is written in the database in snake case, as
//! the report of a run writes it. The test `the_rust_enums_have_the_values_of_the_database` of
//! [`crate::alpha::db`] compares every one with its type in the database.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

/// Where a revision of a test case came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "revision_origin", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum RevisionOrigin {
    Editor,
    Run,
    Sync,
    Import,
}

/// What a personal access token may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "token_role", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum TokenRole {
    Admin,
    Editor,
    Viewer,
    /// May only upload runs that were made outside the server.
    Uploader,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "blob_kind", rename_all = "snake_case")]
pub enum BlobKind {
    KeyFrame,
    /// The difference from the frame of `base_blob_id`.
    DeltaFrame,
    Annotation,
}

/// How the pixels of a picture are packed: the codecs of the screenshot store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "blob_codec", rename_all = "snake_case")]
pub enum BlobCodec {
    WebpLossless,
    Png,
    WebpLossy,
}

/// How a run reached the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "run_trigger", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    Schedule,
    /// "Run now", asked through the API.
    Manual,
    /// A report made outside the server.
    Upload,
}

/// Result of a whole run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "run_exit", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum RunExit {
    Ok,
    Warning,
    Critical,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "platform", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Windows,
    Linux,
    Macos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "browser_engine", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum BrowserEngine {
    Chromium,
    Firefox,
    Webkit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "span_kind", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum SpanKind {
    Run,
    Graph,
    FunctionCall,
    Group,
    Node,
    Detail,
}

/// Result of a span, from best to worst, then the two that are not a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "span_status", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum SpanStatus {
    Ok,
    Warning,
    Critical,
    Failed,
    TimedOut,
    NotExecuted,
}

/// The clock a measure was taken on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "timing_source", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum TimingSource {
    Browser,
    Wall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "value_kind", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ValueKind {
    Variable,
    Output,
    /// A text that was read from the page or from a picture.
    Text,
    /// A line of the console of the browser.
    Console,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "screenshot_role", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ScreenshotRole {
    Success,
    Failure,
    Annotation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum, Deserialize, Serialize, utoipa::ToSchema)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "artifact_kind", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Video,
    NetworkLog,
    DiagnosticTrace,
    /// The way of the run: the nodes that its flow reached, in order (`flow.jsonl` of a report).
    Flow,
    /// The whole log of the run, every source (`log.jsonl` of a report).
    Log,
}
