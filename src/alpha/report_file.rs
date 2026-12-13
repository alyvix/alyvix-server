// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A stored run written back as a report file (`.report.alyvix`), which the runtime and the
//! viewers open as the file of the run.
//!
//! [`gather`] reads the rows of the run, its pictures and its artifacts, within the limit of a
//! report file; [`write`] puts them together on the blocking pool. The test case is the file of
//! the revision of the run, so its entries and the manifest come back as they were stored. The
//! lines of `run.json`, `spans.jsonl` and `values.jsonl` are written from the rows, and the
//! pictures are encoded again into one store: their pixels are the ones of the run, their bytes
//! are not. `flow.jsonl`, `log.jsonl` and the files of `artifacts/` are the stored artifacts.
//!
//! What a stored run does not hold cannot come back: the frames of the store that no span names.
//! A run stored before the server kept the whole log, the name of the test case and the trigger
//! of its report gets a first line in its log that says so; its loop keys that are texts of
//! digits come back as numbers.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use alyvix_format::{Archive, FORMAT_VERSION, Kind, Limits, ReportManifest};
use alyvix_imgstore::{Codec, Frame, Picture, StoreWriter, rebuild_chain};
use anyhow::{Context, anyhow, bail};
use chrono::{FixedOffset, Offset, SecondsFormat, Timelike, Utc};
use sea_orm::{ConnectionTrait, DbErr};
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::alpha::entities::enums::{ArtifactKind, BlobCodec, BrowserEngine, Platform, RunExit, RunTrigger, ScreenshotRole, SpanKind, SpanStatus, TimingSource, ValueKind};
use crate::alpha::ingest::report::ReportTrigger;
use crate::alpha::repositories::runs::{self, FrameRow, ReportParts, Run, RunArtifact, RunSpan, RunValue, ScreenshotRow};
use crate::alpha::runs::run::REPORT_MAX_BYTES;

/// The media type of a report file.
pub const MEDIA_TYPE: &str = "application/vnd.alyvix.report+zip";
/// The end of the name of a report file.
const SUFFIX: &str = ".report.alyvix";
/// The first line of the log of a run that was stored before the whole report was kept.
const STORED_BEFORE: &str = "The server rebuilt this report from a run that it stored before it kept whole reports: the log has only the lines of the browser console, and the name of the test case, the trigger and whether the browser was headless are what the server knows now.";

/// Why a run has no report file.
#[derive(Debug, thiserror::Error)]
pub enum Unavailable {
    #[error("the tenant has no such run")]
    NotFound,
    /// The run ended before the runtime wrote a report: it has no step.
    #[error("the run has no report")]
    NoReport,
    #[error("the parts of the run are larger than a report file")]
    TooLarge,
    #[error(transparent)]
    Db(#[from] DbErr),
}

/// Everything of a run that its report file holds.
pub struct Gathered {
    run: Run,
    parts: ReportParts,
    spans: Vec<RunSpan>,
    shots: Vec<ScreenshotRow>,
    /// The frames of each picture of the run, its key frame first.
    chains: HashMap<i64, Vec<FrameRow>>,
    values: Vec<RunValue>,
    artifacts: Vec<(RunArtifact, Vec<u8>)>,
    /// By span: the places of the loop keys that the report wrote as texts of digits.
    text_keys: HashMap<i32, Vec<i16>>,
}

impl Gathered {
    /// The name of the file: the name of the test case, with `_` for a character that is not
    /// ASCII or that a file name cannot hold, and the start of the run in the time of its host,
    /// as the runtime names it.
    pub fn file_name(&self) -> String {
        let name: String = self.parts.testcase_name.chars().map(|character| if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') { character } else { '_' }).collect();
        // The table keeps an offset of at most 14 hours, which is always valid.
        let offset = FixedOffset::east_opt(i32::from(self.run.utc_offset_minutes) * 60).unwrap_or_else(|| Utc.fix());
        let started = self.run.started_at.with_timezone(&offset);
        format!("{name}_{}_{:03}_UTC{}{SUFFIX}", started.format("%Y%m%d_%H%M%S"), started.nanosecond() / 1_000_000 % 1000, started.format("%z"))
    }
}

/// What the stored parts of a run may take together: no more than the report file that the server
/// takes.
struct Budget(u64);

impl Budget {
    fn take(&mut self, bytes: u64) -> Result<(), Unavailable> {
        self.0 = self.0.checked_sub(bytes).ok_or(Unavailable::TooLarge)?;
        Ok(())
    }
}

fn size(bytes: i64) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// Reads everything of a run of the tenant that its report file holds.
pub async fn gather(db: &impl ConnectionTrait, tenant_id: i32, run_id: Uuid) -> Result<Gathered, Unavailable> {
    let run = runs::find(db, tenant_id, run_id).await?.ok_or(Unavailable::NotFound)?;
    if run.runtime_version.is_none() || run.platform.is_none() {
        return Err(Unavailable::NoReport);
    }
    let spans = runs::spans(db, tenant_id, &run, 0, u64::MAX).await?;
    if spans.is_empty() {
        return Err(Unavailable::NoReport);
    }
    let parts = runs::report_parts(db, tenant_id, &run).await?.ok_or(Unavailable::NotFound)?;
    let mut budget = Budget(REPORT_MAX_BYTES);
    budget.take(parts.archive.len() as u64)?;
    let listed = runs::artifacts(db, tenant_id, &run).await?;
    for artifact in &listed {
        budget.take(size(artifact.size_bytes))?;
    }
    let mut artifacts = Vec::with_capacity(listed.len());
    for listed in listed {
        let stored = runs::artifact(db, tenant_id, run.id, listed.kind, listed.number).await?.ok_or_else(|| DbErr::RecordNotFound(format!("the artifact {:?} of the run {}", listed.kind, run.id)))?;
        let mut data = Vec::with_capacity(usize::try_from(stored.size_bytes).unwrap_or(0));
        for (&seq, &length) in stored.seqs.iter().zip(&stored.sizes) {
            let piece = runs::artifact_bytes(db, tenant_id, (stored.id, stored.started_at), seq, 0, length).await?;
            data.extend(piece.ok_or_else(|| DbErr::RecordNotFound(format!("the piece {seq} of the artifact {}", stored.id)))?);
        }
        if data.len() as u64 != size(stored.size_bytes) {
            return Err(DbErr::Custom(format!("the pieces of the artifact {} do not have its size", stored.id)).into());
        }
        artifacts.push((listed, data));
    }
    let shots = runs::screenshots(db, tenant_id, &run).await?;
    let mut chains = HashMap::new();
    for shot in &shots {
        if let Entry::Vacant(slot) = chains.entry(shot.blob_id) {
            let chain = runs::chain(db, tenant_id, shot.blob_id).await?;
            budget.take(chain.iter().map(|frame| frame.data.len() as u64).sum())?;
            slot.insert(chain);
        }
    }
    let values = runs::values(db, tenant_id, &run, 0, u64::MAX).await?;
    let text_keys = runs::text_keys(db, tenant_id, &run).await?.into_iter().map(|keys| (keys.span_id, keys.text_keys)).collect();
    Ok(Gathered { run, parts, spans, shots, chains, values, artifacts, text_keys })
}

fn codec(codec: BlobCodec) -> Codec {
    match codec {
        BlobCodec::WebpLossless => Codec::WebpLossless,
        BlobCodec::Png => Codec::Png,
        BlobCodec::WebpLossy => Codec::WebpLossy,
    }
}

/// The picture that `chain` ends with. The rows are not trusted: the chain must start with a key
/// frame, and `rebuild_chain` checks every frame.
pub fn picture(chain: &[FrameRow]) -> anyhow::Result<Picture> {
    if chain.first().is_none_or(|key| key.base_blob_id.is_some()) {
        bail!("the chain reaches no key frame of the tenant within 16 delta frames");
    }
    let frames = chain
        .iter()
        .map(|row| Ok(Frame { codec: codec(row.codec), width: u32::try_from(row.width)?, height: u32::try_from(row.height)?, pixels_sha256: row.pixels_sha256.as_slice().try_into()?, payload: &row.data }))
        .collect::<anyhow::Result<Vec<Frame<'_>>>>()?;
    Ok(rebuild_chain(&frames)?)
}

#[derive(Serialize)]
struct Viewport {
    width: i32,
    height: i32,
}

#[derive(Serialize)]
struct Browser<'a> {
    engine: BrowserEngine,
    version: &'a str,
    headless: bool,
    viewport: Viewport,
    device_scale_factor: f32,
}

#[derive(Serialize)]
struct Video<'a> {
    file: &'a str,
    start_us: i64,
}

/// `run.json`, its members in the order of the runtime.
#[derive(Serialize)]
struct RunLine<'a> {
    testcase_name: &'a str,
    hostname: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
    runtime_version: &'a str,
    platform: Platform,
    trigger: ReportTrigger,
    arguments: &'a Value,
    started_at: String,
    utc_offset_minutes: i16,
    duration_us: i64,
    exit: RunExit,
    state: i16,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_message: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    browser: Option<Browser<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    videos: Vec<Video<'a>>,
}

/// One line of `spans.jsonl`.
#[derive(Serialize)]
struct SpanLine<'a> {
    span_id: i32,
    parent_span_id: Option<i32>,
    kind: SpanKind,
    #[serde(rename = "ref")]
    reference: Map<String, Value>,
    name: &'a str,
    iteration: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_offset_us: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wall_us: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_us: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timing_source: Option<TimingSource>,
    status: SpanStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    critical_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_message: Option<&'a str>,
    #[serde(skip_serializing_if = "Map::is_empty")]
    attributes: Map<String, Value>,
    #[serde(skip_serializing_if = "Map::is_empty")]
    screenshots: Map<String, Value>,
}

/// One line of `values.jsonl`.
#[derive(Serialize)]
struct ValueLine<'a> {
    offset_us: i64,
    span_id: i32,
    kind: ValueKind,
    name: &'a str,
    #[serde(rename = "type")]
    data_type: &'a str,
    value: &'a Value,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
}

/// One line of `log.jsonl`, for a run whose whole log was not kept.
#[derive(Serialize)]
struct LogLine<'a> {
    offset_us: i64,
    source: &'static str,
    level: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    span_id: Option<i32>,
}

/// The reference of a span from the columns that keep it: `item_ref` is the graph, then
/// `/node/<id>`, `/group/<id>` and `/detail/<name>`. An identifier has no `/`; a detail is last.
fn reference(graph_ref: Option<&str>, item_ref: &str) -> anyhow::Result<Map<String, Value>> {
    let mut reference = Map::new();
    let mut rest = match graph_ref {
        Some(graph) => {
            reference.insert("graph".to_owned(), Value::from(graph));
            item_ref.strip_prefix(graph).with_context(|| format!("the item {item_ref:?} does not start with its graph"))?
        }
        None => item_ref,
    };
    for word in ["node", "group"] {
        if let Some(after) = rest.strip_prefix(&format!("/{word}/")) {
            let end = after.find('/').unwrap_or(after.len());
            reference.insert(word.to_owned(), Value::from(&after[..end]));
            rest = &after[end..];
        }
    }
    if let Some(detail) = rest.strip_prefix("/detail/") {
        reference.insert("detail".to_owned(), Value::from(detail));
        rest = "";
    }
    if !rest.is_empty() {
        bail!("the item {item_ref:?} cannot be read");
    }
    Ok(reference)
}

/// A loop key as the report wrote it. The column keeps texts: a key that reads as a whole number
/// is given back as a number, unless the report wrote it as a text.
fn loop_key(key: &str, text: bool) -> Value {
    match key.parse::<i64>() {
        Ok(number) if !text && number.to_string() == key => Value::from(number),
        _ => Value::from(key),
    }
}

fn lines<T: Serialize>(lines: impl IntoIterator<Item = T>) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for line in lines {
        serde_json::to_writer(&mut bytes, &line)?;
        bytes.push(b'\n');
    }
    Ok(bytes)
}

fn report_trigger(parts: &ReportParts, trigger: RunTrigger) -> ReportTrigger {
    match parts.report_trigger.as_deref() {
        Some("schedule") => ReportTrigger::Schedule,
        Some("editor") => ReportTrigger::Editor,
        Some(_) => ReportTrigger::Manual,
        // A run stored before the trigger of its report was kept.
        None if trigger == RunTrigger::Schedule => ReportTrigger::Schedule,
        None => ReportTrigger::Manual,
    }
}

/// `screenshots/run.axs` with the pictures of the run, each once, and the frame of each picture.
fn screenshots(gathered: &Gathered) -> anyhow::Result<(Vec<u8>, HashMap<i64, usize>)> {
    let mut writer = StoreWriter::new(Codec::WebpLossless)?;
    let mut frames = HashMap::new();
    for shot in &gathered.shots {
        if let Entry::Vacant(slot) = frames.entry(shot.blob_id) {
            let chain = gathered.chains.get(&shot.blob_id).with_context(|| format!("the picture {} was not read", shot.blob_id))?;
            let picture = picture(chain).with_context(|| format!("rebuilding the picture {}", shot.blob_id))?;
            slot.insert(writer.push(&picture)?);
        }
    }
    Ok((writer.finish()?, frames))
}

/// Writes the report file of a run. Blocking: it encodes pictures and compresses entries.
pub fn write(gathered: &Gathered) -> anyhow::Result<Vec<u8>> {
    let (run, parts) = (&gathered.run, &gathered.parts);
    let testcase = Archive::read(&parts.archive, &Limits::default()).context("the file of the revision of the run")?;
    let manifest = testcase.testcase_manifest()?;
    let mut report = Archive::new(Kind::Report);
    for path in testcase.paths() {
        report.insert(&format!("testcase/{path}"), testcase.get(path).unwrap_or_default().to_vec())?;
    }
    report.set_report_manifest(&ReportManifest { format: FORMAT_VERSION, run_id: run.id, testcase_id: manifest.testcase_id, logic_sha256: manifest.logic_sha256, content_sha256: manifest.content_sha256 })?;

    let mut videos = Vec::new();
    let mut log_kept = false;
    for (artifact, data) in &gathered.artifacts {
        let path = match artifact.kind {
            ArtifactKind::Video => {
                let file = artifact.file_name.as_deref().with_context(|| format!("the video {} has no file name", artifact.number))?;
                videos.extend(artifact.start_offset_us.map(|start_us| Video { file, start_us }));
                format!("artifacts/{file}")
            }
            ArtifactKind::NetworkLog => "artifacts/network.har".to_owned(),
            ArtifactKind::DiagnosticTrace => "artifacts/diagnostic.zip".to_owned(),
            ArtifactKind::Flow => "flow.jsonl".to_owned(),
            ArtifactKind::Log => {
                log_kept = true;
                "log.jsonl".to_owned()
            }
        };
        report.insert(&path, data.clone())?;
    }

    let platform = run.platform.ok_or_else(|| anyhow!("the run has no platform"))?;
    let browser = match (run.browser, &run.browser_version, run.viewport_width, run.viewport_height, run.scale_factor) {
        // A run on this server has no window; an uploaded run stored before the flag was kept is
        // taken as one without a window too.
        (Some(engine), Some(version), Some(width), Some(height), Some(scale)) => Some(Browser { engine, version, headless: parts.browser_headless.unwrap_or(true), viewport: Viewport { width, height }, device_scale_factor: scale }),
        _ => None,
    };
    let micros = run.started_at.nanosecond() / 1000 % 1000;
    let run_line = RunLine {
        testcase_name: &parts.testcase_name,
        hostname: &run.hostname,
        user: run.runner_identity.as_deref(),
        runtime_version: run.runtime_version.as_deref().unwrap_or_default(),
        platform,
        trigger: report_trigger(parts, run.trigger),
        arguments: &run.arguments,
        started_at: run.started_at.to_rfc3339_opts(if micros == 0 { SecondsFormat::Millis } else { SecondsFormat::Micros }, true),
        utc_offset_minutes: run.utc_offset_minutes,
        duration_us: run.duration_us,
        exit: run.exit,
        state: run.state,
        error_code: run.error_code.as_deref(),
        error_message: run.error_message.as_deref(),
        browser,
        videos,
    };
    let mut run_json = serde_json::to_vec_pretty(&run_line)?;
    run_json.push(b'\n');
    report.insert("run.json", run_json)?;

    let (store, frames) = screenshots(gathered)?;
    if !frames.is_empty() {
        report.insert("screenshots/run.axs", store)?;
    }
    let mut span_lines = Vec::with_capacity(gathered.spans.len());
    for span in &gathered.spans {
        let mut attributes = span.attributes.as_ref().and_then(Value::as_object).cloned().unwrap_or_default();
        attributes.extend(span.metrics.as_object().cloned().unwrap_or_default());
        let mut shots = Map::new();
        for shot in gathered.shots.iter().filter(|shot| shot.span_id == span.span_id) {
            let name = match shot.role {
                ScreenshotRole::Success => "on_success",
                ScreenshotRole::Failure => "on_failure",
                ScreenshotRole::Annotation => "annotation",
            };
            shots.insert(name.to_owned(), Value::from(frames.get(&shot.blob_id).copied().unwrap_or_default()));
        }
        span_lines.push(SpanLine {
            span_id: span.span_id,
            parent_span_id: span.parent_span_id,
            kind: span.kind,
            reference: reference(span.graph_ref.as_deref(), &span.item_ref)?,
            name: &span.name,
            iteration: span.iteration.iter().zip(0_i16..).map(|(key, place)| loop_key(key, gathered.text_keys.get(&span.span_id).is_some_and(|texts| texts.contains(&place)))).collect(),
            start_offset_us: span.start_offset_us,
            wall_us: span.wall_us,
            duration_us: span.duration_us,
            timing_source: span.timing_source,
            status: span.status,
            warning_ms: span.warning_ms,
            critical_ms: span.critical_ms,
            timeout_ms: span.timeout_ms,
            error_code: span.error_code.as_deref(),
            error_message: span.error_message.as_deref(),
            attributes,
            screenshots: shots,
        });
    }
    report.insert("spans.jsonl", lines(span_lines)?)?;

    // A value that names no span belongs to the run, whose span is the first one.
    let run_span = gathered.spans.iter().find(|span| span.kind == SpanKind::Run).map_or(1, |span| span.span_id);
    let (console, values): (Vec<&RunValue>, Vec<&RunValue>) = gathered.values.iter().partition(|value| value.kind == ValueKind::Console);
    let value_lines = values.into_iter().map(|value| ValueLine {
        offset_us: value.offset_us,
        span_id: value.span_id.unwrap_or(run_span),
        kind: value.kind,
        name: &value.name,
        data_type: &value.data_type,
        value: &value.value,
        truncated: value.truncated,
    });
    report.insert("values.jsonl", lines(value_lines)?)?;
    if !log_kept && parts.stored_before {
        let note = LogLine { offset_us: 0, source: "runtime", level: "warning", message: STORED_BEFORE, span_id: None };
        let console = console.into_iter().map(|line| LogLine { offset_us: line.offset_us, source: "browser_console", level: &line.name, message: line.value.as_str().unwrap_or_default(), span_id: line.span_id });
        report.insert("log.jsonl", lines(std::iter::once(note).chain(console))?)?;
    }
    Ok(report.to_bytes()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_of_a_span_is_read_back_from_its_item() {
        let read = |graph: Option<&str>, item: &str| Value::Object(reference(graph, item).unwrap());
        assert_eq!(read(None, ""), serde_json::json!({}));
        assert_eq!(read(Some("main"), "main"), serde_json::json!({"graph": "main"}));
        assert_eq!(read(Some("main"), "main/node/n2"), serde_json::json!({"graph": "main", "node": "n2"}));
        assert_eq!(read(Some("f"), "f/group/g1/detail/a/b c"), serde_json::json!({"graph": "f", "group": "g1", "detail": "a/b c"}));
        assert_eq!(read(Some("main"), "main/node/n2/detail/ttfb"), serde_json::json!({"graph": "main", "node": "n2", "detail": "ttfb"}));
        assert!(reference(Some("main"), "other/node/n2").is_err());
        assert!(reference(Some("main"), "main/surprise").is_err());
    }

    #[test]
    fn a_loop_key_that_reads_as_a_whole_number_is_a_number_unless_the_report_wrote_a_text() {
        assert_eq!([loop_key("2", false), loop_key("-3", false), loop_key("b", false), loop_key("02", false), loop_key("2.5", false)], [Value::from(2), Value::from(-3), Value::from("b"), Value::from("02"), Value::from("2.5")]);
        assert_eq!(loop_key("2", true), Value::from("2"));
    }
}
