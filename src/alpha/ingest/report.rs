// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A report file, read as untrusted input into the rows that the database stores, and a test
//! case file, read the same way into a revision.
//!
//! Nothing here touches the database. [`read`] unpacks the archive, checks its hashes and decodes
//! every picture, [`read_testcase`] unpacks and checks: it is blocking work, and the caller runs
//! it on the blocking pool.

use std::borrow::Cow;
use std::collections::HashSet;

use alyvix_format::{Archive, Kind, Limits, ReportManifest, TestcaseManifest};
use alyvix_imgstore::{Codec, Store};
use chrono::{DateTime, Utc};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::alpha::entities::enums::{ArtifactKind, BlobCodec, BlobKind, BrowserEngine, Platform, RunExit, SpanKind, SpanStatus, TimingSource, ValueKind};
use crate::alpha::runs::pool::BROWSER_ENGINE;

/// The most lines of `spans.jsonl`, of `values.jsonl` and of `log.jsonl` that a report may have.
const MAX_LINES: usize = 200_000;
/// The longest name of a metric, as the table of the metrics allows.
const METRIC_NAME_MAX: usize = 200;
/// The longest name of a test case, as the table of the test cases allows.
pub const TESTCASE_NAME_MAX: usize = 100;
/// The most pictures of a report, the most pixels of one picture, and the most pixels of all
/// together. A picture of one colour is a few bytes however large it is, so without these limits
/// a small report could cost hours of decoding. The screenshots that fit a report file stay far
/// below them.
const MAX_PICTURES: usize = 10_000;
const MAX_PICTURE_PIXELS: u64 = 50_000_000;
const MAX_REPORT_PIXELS: u64 = 8_000_000_000;

const RUN: &str = "run.json";
const SPANS: &str = "spans.jsonl";
const VALUES: &str = "values.jsonl";
const LOG: &str = "log.jsonl";
const FLOW: &str = "flow.jsonl";
const SCREENSHOTS: &str = "screenshots/run.axs";
const TESTCASE: &str = "testcase/";
/// Where a report keeps the files that `run.json` names as its videos.
const VIDEOS: &str = "artifacts/";
/// The video of a report of a runtime that does not write `videos` in `run.json`.
const FIRST_VIDEO: &str = "video.webm";
/// The other artifacts that are stored, each once. The way of the run is one of them: the nodes
/// that the flow reached, in order, which a replay of the run on its graph follows. The whole log
/// is another, so that the run can be given back as a report file.
const ARTIFACTS: [(&str, ArtifactKind, &str); 4] = [
    (FLOW, ArtifactKind::Flow, "application/x-ndjson"),
    ("artifacts/network.har", ArtifactKind::NetworkLog, "application/json"),
    ("artifacts/diagnostic.zip", ArtifactKind::DiagnosticTrace, "application/zip"),
    (LOG, ArtifactKind::Log, "application/x-ndjson"),
];

/// Why a report or a test case file is refused. The messages name the file, never the server, so
/// a user may read them.
#[derive(Debug, thiserror::Error)]
pub enum Invalid {
    #[error("{0}")]
    Archive(#[from] alyvix_format::Error),
    #[error("the screenshots of the report cannot be read: {0}")]
    Screenshots(#[from] alyvix_imgstore::Error),
    #[error("line {line} of {entry} is not valid: {message}")]
    Line { entry: &'static str, line: usize, message: String },
    #[error("the report is not valid: {0}")]
    Rule(String),
    #[error("the file is a report, not a test case")]
    NotATestcase,
}

fn rule<T>(message: impl Into<String>) -> Result<T, Invalid> {
    Err(Invalid::Rule(message.into()))
}

/// A count or a time of a report: never negative, and it fits a column of the database.
fn natural<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    i64::try_from(u64::deserialize(deserializer)?).map_err(D::Error::custom)
}

fn optional_natural<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    Option::<u64>::deserialize(deserializer)?.map(|number| i64::try_from(number).map_err(D::Error::custom)).transpose()
}

/// The number of a span: from 1, and it fits a column of the database.
fn span_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    optional_span_number(deserializer)?.ok_or_else(|| D::Error::custom("the number of a span is missing"))
}

fn optional_span_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i32>, D::Error> {
    let number = Option::<u32>::deserialize(deserializer)?;
    number.map(|number| i32::try_from(number).ok().filter(|number| *number >= 1).ok_or_else(|| D::Error::custom("the number of a span starts from 1"))).transpose()
}

/// Who started the run, as its report says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportTrigger {
    Manual,
    Schedule,
    Editor,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Viewport {
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Browser {
    pub engine: BrowserEngine,
    pub version: String,
    pub headless: bool,
    pub viewport: Viewport,
    pub device_scale_factor: f32,
}

/// A video that the report holds under `artifacts/`, and when it began.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Video {
    pub file: String,
    /// On the clock of the machine, in microseconds from the start of the run.
    #[serde(deserialize_with = "natural")]
    pub start_us: i64,
}

/// `run.json`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub testcase_name: String,
    pub hostname: String,
    /// The account of the operating system that ran the test case.
    pub user: Option<String>,
    pub runtime_version: String,
    pub platform: Platform,
    /// As the report says it; the row has also the trigger that the server knows.
    pub trigger: ReportTrigger,
    /// The value of a secret is "***".
    pub arguments: Map<String, Value>,
    pub started_at: DateTime<Utc>,
    pub utc_offset_minutes: i16,
    #[serde(deserialize_with = "natural")]
    pub duration_us: i64,
    pub exit: RunExit,
    pub state: i16,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub browser: Option<Browser>,
    #[serde(default)]
    pub videos: Vec<Video>,
}

/// The item of the definition that a span belongs to.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    pub graph: Option<String>,
    pub node: Option<String>,
    pub group: Option<String>,
    pub detail: Option<String>,
}

impl Reference {
    /// One text for the whole reference, the same across the runs of a definition: the graph,
    /// then `node/<id>` or `group/<id>`, then `detail/<name>`. Empty for the span of the run.
    pub fn item_ref(&self) -> String {
        let parts = [("node", &self.node), ("group", &self.group), ("detail", &self.detail)];
        let mut item = self.graph.clone().unwrap_or_default();
        for (word, id) in parts {
            if let Some(id) = id {
                item.push_str(&format!("/{word}/{id}"));
            }
        }
        item
    }
}

/// A loop key: a number or a text.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum LoopKey {
    Number(i64),
    Text(String),
}

impl LoopKey {
    /// A text that reads as a whole number, such as `"2"`: kept as a text, it would come back as a number.
    pub fn is_numeric_text(&self) -> bool {
        matches!(self, Self::Text(text) if text.parse::<i64>().is_ok_and(|number| number.to_string() == *text))
    }

    pub fn into_text(self) -> String {
        match self {
            Self::Number(number) => number.to_string(),
            Self::Text(text) => text,
        }
    }
}

/// The frames of `screenshots/run.axs` taken for a span, by their number in the store.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Screenshots {
    pub on_success: Option<usize>,
    pub on_failure: Option<usize>,
    pub annotation: Option<usize>,
}

/// One line of `spans.jsonl`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Span {
    #[serde(deserialize_with = "span_number")]
    pub span_id: i32,
    #[serde(deserialize_with = "optional_span_number")]
    pub parent_span_id: Option<i32>,
    pub kind: SpanKind,
    #[serde(rename = "ref")]
    pub reference: Reference,
    pub name: String,
    pub iteration: Vec<LoopKey>,
    #[serde(default, deserialize_with = "optional_natural")]
    pub start_offset_us: Option<i64>,
    #[serde(default, deserialize_with = "optional_natural")]
    pub wall_us: Option<i64>,
    #[serde(default, deserialize_with = "optional_natural")]
    pub duration_us: Option<i64>,
    pub timing_source: Option<TimingSource>,
    pub status: SpanStatus,
    pub warning_ms: Option<f64>,
    pub critical_ms: Option<f64>,
    pub timeout_ms: Option<f64>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// The attributes that are not numbers. The numbers are in `metrics`.
    #[serde(default)]
    pub attributes: Map<String, Value>,
    #[serde(default)]
    pub screenshots: Screenshots,
    /// The attributes that are numbers, by name.
    #[serde(skip)]
    pub metrics: Vec<(String, f64)>,
}

/// A node of a graph, as a line of `flow.jsonl` names it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "read only to refuse a line that does not follow the rules")]
struct FlowNode {
    graph: String,
    node: String,
}

/// How a node of the flow ended.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FlowStatus {
    Ok,
    Failed,
    TimedOut,
}

/// One line of `flow.jsonl`: a node that the flow of the run reached. The lines are stored as
/// they are, as one artifact; they are read only so that a file with other lines is refused.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "read only to refuse a line that does not follow the rules")]
struct FlowLine {
    #[serde(rename = "ref")]
    reference: FlowNode,
    call_stack: Option<Vec<FlowNode>>,
    iteration: Vec<LoopKey>,
    #[serde(deserialize_with = "natural")]
    start_offset_us: i64,
    #[serde(default, deserialize_with = "optional_natural")]
    wall_us: Option<i64>,
    /// For how long the clock of the measures had stood still when the node began.
    #[serde(default, deserialize_with = "optional_natural")]
    unmeasured_us: Option<i64>,
    status: Option<FlowStatus>,
    #[serde(default, deserialize_with = "optional_span_number")]
    span_id: Option<i32>,
}

/// One line of `values.jsonl`, or a line of the console of the browser from `log.jsonl`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueLine {
    #[serde(deserialize_with = "natural")]
    pub offset_us: i64,
    #[serde(deserialize_with = "optional_span_number")]
    pub span_id: Option<i32>,
    pub kind: ValueKind,
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: String,
    pub value: Value,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LogSource {
    Runtime,
    BrowserConsole,
    User,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogLine {
    #[serde(deserialize_with = "natural")]
    offset_us: i64,
    source: LogSource,
    /// `debug`, `info`, `warning` or `error`.
    level: String,
    message: String,
    #[serde(default, deserialize_with = "optional_span_number")]
    span_id: Option<i32>,
}

/// One frame of the screenshot store, as a row of the table of the pictures.
#[derive(Debug)]
pub struct Frame {
    pub kind: BlobKind,
    /// The frame of this report that a delta frame is the difference from.
    pub base: Option<usize>,
    pub width: i32,
    pub height: i32,
    pub codec: BlobCodec,
    pub pixels_sha256: [u8; 32],
    /// What makes the picture the same as another one of the tenant: the hash of the payload of
    /// a key frame; for a delta frame the hash of the hash of its base and of its payload, as
    /// the same difference from another base is another picture.
    pub sha256: [u8; 32],
    pub data: Vec<u8>,
}

#[derive(Debug)]
pub struct Artifact {
    pub kind: ArtifactKind,
    pub content_type: &'static str,
    /// When a video began, in microseconds from the start of the run on the clock of the
    /// machine; `None` for the other artifacts and for a video of an older runtime.
    pub start_offset_us: Option<i64>,
    /// The place of a video in `videos`; 0 for the other artifacts.
    pub number: i16,
    /// The name of a video under `artifacts/`, one that [`video_file`] allows; `None` for the
    /// other artifacts.
    pub file_name: Option<String>,
    pub sha256: [u8; 32],
    pub data: Vec<u8>,
}

/// A name that the runtime gives a video: `video.webm`, or `video-<one or two digits>.webm`. Only
/// such a name becomes the name of a file, so a report cannot name another entry or a path.
fn video_file(name: &str) -> bool {
    match name.strip_prefix("video").and_then(|rest| rest.strip_suffix(".webm")) {
        Some("") => true,
        Some(rest) => rest.strip_prefix('-').is_some_and(|digits| (1..=2).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())),
        None => false,
    }
}

/// The test case inside a report.
#[derive(Debug)]
pub struct Definition {
    /// The archive file of the test case, written again from the entries of the report.
    pub archive: Vec<u8>,
    /// `testcase.json` and `layout.json`, for a viewer that does not unpack the archive.
    pub graph: Value,
    pub required_capabilities: Vec<String>,
    /// The text of `requirements.txt`, a byte that is not UTF-8 replaced as the runtime does;
    /// `None` when the test case has none.
    pub requirements: Option<String>,
}

/// A report that is whole and follows the rules.
#[derive(Debug)]
pub struct Report {
    pub manifest: ReportManifest,
    pub run: Run,
    pub spans: Vec<Span>,
    pub values: Vec<ValueLine>,
    pub definition: Definition,
    pub frames: Vec<Frame>,
    pub artifacts: Vec<Artifact>,
}

/// A JSON text with every escaped zero character (`\u0000`) replaced by U+FFFD. PostgreSQL stores
/// no zero character in a text: a run whose report has one, for example in a line of the console
/// of a page, would get no row at all.
fn without_zero_characters(json: &[u8]) -> Cow<'_, [u8]> {
    const ZERO: &[u8] = br"\u0000";
    if !json.windows(ZERO.len()).any(|window| window == ZERO) {
        return Cow::Borrowed(json);
    }
    let mut clean = Vec::with_capacity(json.len());
    let mut rest = json;
    while let Some(at) = rest.iter().position(|byte| *byte == b'\\') {
        // A backslash escapes what follows it: the second one of `\\u0000` starts no zero.
        let (escape, written) = if rest[at..].starts_with(ZERO) { (ZERO.len(), &br"\ufffd"[..]) } else { (2.min(rest.len() - at), &rest[at..]) };
        clean.extend_from_slice(&rest[..at]);
        clean.extend_from_slice(&written[..escape]);
        rest = &rest[at + escape..];
    }
    clean.extend_from_slice(rest);
    Cow::Owned(clean)
}

fn json_entry<T: DeserializeOwned>(archive: &Archive, entry: &'static str) -> Result<T, Invalid> {
    let bytes = archive.get(entry).ok_or_else(|| Invalid::Rule(format!("{entry} is missing")))?;
    serde_json::from_slice(&without_zero_characters(bytes)).map_err(|error| Invalid::Line { entry, line: error.line(), message: error.to_string() })
}

/// The lines of an entry that may be missing.
fn lines<T: DeserializeOwned>(archive: &Archive, entry: &'static str) -> Result<Vec<T>, Invalid> {
    let Some(bytes) = archive.get(entry) else {
        return Ok(Vec::new());
    };
    let bytes = without_zero_characters(bytes);
    let text = std::str::from_utf8(&bytes).map_err(|_| Invalid::Rule(format!("{entry} is not UTF-8 text")))?;
    let mut read = Vec::new();
    for (index, line) in text.lines().enumerate().filter(|(_, line)| !line.trim().is_empty()) {
        if read.len() >= MAX_LINES {
            return rule(format!("{entry} has more than {MAX_LINES} lines"));
        }
        read.push(serde_json::from_str(line).map_err(|error: serde_json::Error| Invalid::Line { entry, line: index + 1, message: error.to_string() })?);
    }
    Ok(read)
}

/// The test case of the report as an archive of its own. The report was verified, so the hashes
/// of its manifest are the ones of these entries.
fn definition(report: &Archive) -> Result<Definition, Invalid> {
    let mut testcase = Archive::new(Kind::Testcase);
    let entries: Vec<&str> = report.paths().filter_map(|path| path.strip_prefix(TESTCASE)).collect();
    for path in entries {
        let data = report.get(&format!("{TESTCASE}{path}")).unwrap_or_default();
        testcase.insert(path, data.to_vec())?;
    }
    stored(&testcase)
}

/// What a revision stores of a test case archive whose hashes were verified.
fn stored(testcase: &Archive) -> Result<Definition, Invalid> {
    let manifest = testcase.testcase_manifest()?;
    let entry = |name: &str| testcase.get(name).map(|json| serde_json::from_slice::<Value>(&without_zero_characters(json))).transpose().map_err(|_| Invalid::Rule(format!("{name} of the test case is not JSON")));
    let testcase_json = entry("testcase.json")?;
    let mut required_capabilities: Vec<String> = serde_json::to_value(&manifest.required_capabilities).and_then(serde_json::from_value).map_err(|error| Invalid::Rule(error.to_string()))?;
    if required_capabilities.iter().any(|capability| capability == "browser") {
        // The browser of the test case is its engine; an engine that is not known adds nothing,
        // and the runtime says what is wrong when the run starts.
        let engine = testcase_json.as_ref().and_then(|testcase| testcase.pointer("/settings/browser/engine")).filter(|engine| BrowserEngine::deserialize(*engine).is_ok()).and_then(Value::as_str);
        required_capabilities.extend(engine.map(|engine| format!("{BROWSER_ENGINE}{engine}")));
    }
    let graph = json!({"testcase": testcase_json, "layout": entry("layout.json")?});
    let requirements = testcase.get("requirements.txt").map(|text| String::from_utf8_lossy(text).replace('\0', "\u{fffd}"));
    Ok(Definition { archive: testcase.to_bytes()?, graph, required_capabilities, requirements })
}

/// Refuses pictures that would cost too much to decode: `sizes` holds the width and the height of
/// each.
fn pictures_fit(sizes: impl ExactSizeIterator<Item = (u32, u32)>) -> Result<(), Invalid> {
    if sizes.len() > MAX_PICTURES {
        return rule(format!("it has more than {MAX_PICTURES} screenshots. Take fewer screenshots in the settings of the test case"));
    }
    let mut total: u64 = 0;
    for (width, height) in sizes {
        let pixels = u64::from(width) * u64::from(height);
        if pixels > MAX_PICTURE_PIXELS {
            return rule(format!("a screenshot is {width} x {height} pixels, more than {} megapixels. Use a smaller viewport in the settings of the test case", MAX_PICTURE_PIXELS / 1_000_000));
        }
        total = total.saturating_add(pixels);
    }
    if total > MAX_REPORT_PIXELS {
        return rule(format!("its screenshots have more than {} megapixels together. Take fewer screenshots in the settings of the test case", MAX_REPORT_PIXELS / 1_000_000));
    }
    Ok(())
}

/// The frames of the store. Every picture is decoded once, so a frame that cannot be shown is
/// never stored.
fn frames(bytes: &[u8]) -> Result<Vec<Frame>, Invalid> {
    let store = Store::open(bytes)?;
    pictures_fit(store.frames().iter().map(|frame| (frame.width, frame.height)))?;
    for picture in store.pictures() {
        picture?;
    }
    let mut frames: Vec<Frame> = Vec::with_capacity(store.frames().len());
    for (index, info) in store.frames().iter().enumerate() {
        let data = store.payload(index)?.to_vec();
        let base = info.base.and_then(|base| usize::try_from(base).ok());
        let mut hash = Sha256::new();
        if let Some(base) = base {
            // The store was checked: the base of a frame comes before it.
            let base = frames.get(base).ok_or_else(|| Invalid::Rule("a frame comes before its base".to_owned()))?;
            hash.update(base.sha256);
        }
        hash.update(&data);
        let side = |pixels: u32| i32::try_from(pixels).map_err(|_| Invalid::Rule("a picture is too large".to_owned()));
        frames.push(Frame {
            kind: if base.is_some() { BlobKind::DeltaFrame } else { BlobKind::KeyFrame },
            base,
            width: side(info.width)?,
            height: side(info.height)?,
            codec: match info.codec {
                Codec::WebpLossless => BlobCodec::WebpLossless,
                Codec::Png => BlobCodec::Png,
                Codec::WebpLossy => BlobCodec::WebpLossy,
            },
            pixels_sha256: info.pixels_sha256,
            sha256: hash.finalize().into(),
            data,
        });
    }
    Ok(frames)
}

/// The rules that the types cannot say, and the split of the attributes of a span.
fn check(run: &Run, spans: &mut [Span], values: &[ValueLine], frames: usize) -> Result<(), Invalid> {
    if !(1..=TESTCASE_NAME_MAX).contains(&run.testcase_name.chars().count()) {
        return rule("the name of the test case has no character or more than 100");
    }
    if !(-840..=840).contains(&run.utc_offset_minutes) || !(0..=3).contains(&run.state) {
        return rule("the offset from UTC or the state of the run is out of range");
    }
    if run.browser.as_ref().is_some_and(|browser| browser.viewport.width < 1 || browser.viewport.height < 1 || browser.device_scale_factor.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)) {
        return rule("the viewport or the scale factor of the browser is out of range");
    }
    if spans.is_empty() {
        return rule("the report has no span");
    }
    let mut known = HashSet::with_capacity(spans.len());
    for span in spans.iter_mut() {
        let number = span.span_id;
        // The parent of a span was made before it; only the span of the run has none.
        match span.parent_span_id {
            None if span.kind == SpanKind::Run => {}
            Some(parent) if span.kind != SpanKind::Run && known.contains(&parent) => {}
            _ => return rule(format!("the span {number} has no parent among the spans before it")),
        }
        if !known.insert(number) {
            return rule(format!("the span {number} is in the report twice"));
        }
        let timed = span.start_offset_us.is_some() && span.wall_us.is_some() && span.duration_us.is_some() && span.timing_source.is_some();
        if span.status != SpanStatus::NotExecuted && !timed {
            return rule(format!("the span {number} was executed and has no times"));
        }
        let shots = [span.screenshots.on_success, span.screenshots.on_failure, span.screenshots.annotation];
        if shots.into_iter().flatten().any(|frame| frame >= frames) {
            return rule(format!("the span {number} names a screenshot that the report does not have"));
        }
        for (name, value) in std::mem::take(&mut span.attributes) {
            match value.as_f64() {
                Some(number) if (1..=METRIC_NAME_MAX).contains(&name.chars().count()) && number.is_finite() => span.metrics.push((name, number)),
                Some(_) => return rule(format!("the span {number} has a metric with a name that is empty or too long")),
                None if value.is_object() || value.is_array() => return rule(format!("the attribute \"{name}\" of the span {number} is not a text, a number or a truth value")),
                None => drop(span.attributes.insert(name, value)),
            }
        }
    }
    if values.iter().any(|value| value.span_id.is_some_and(|span| !known.contains(&span))) {
        return rule("a value belongs to a span that the report does not have");
    }
    Ok(())
}

/// Keeps the code of a failure only when it is a short word, and cuts its message, as the
/// failures that the server writes itself.
fn bound(code: &mut Option<String>, message: &mut Option<String>) {
    let (word, text) = super::bounded(code.as_deref().unwrap_or_default(), message.as_deref().unwrap_or_default());
    let word = word.to_owned();
    *code = code.is_some().then_some(word);
    *message = message.is_some().then_some(text);
}

/// Reads a report file. The bytes are not trusted.
pub fn read(bytes: &[u8], limits: &Limits) -> Result<Report, Invalid> {
    let mut archive = Archive::read(bytes, limits)?;
    if archive.kind() != Kind::Report {
        return rule("the file is a test case, not a report");
    }
    archive.verify()?;
    let manifest = archive.report_manifest()?;
    let mut run: Run = json_entry(&archive, RUN)?;
    let mut spans: Vec<Span> = lines(&archive, SPANS)?;
    // The texts of a failure are written by the runtime of the run, which is not trusted.
    bound(&mut run.error_code, &mut run.error_message);
    spans.iter_mut().for_each(|span| bound(&mut span.error_code, &mut span.error_message));
    let mut values: Vec<ValueLine> = lines(&archive, VALUES)?;
    // Of the log only the console of the browser is stored, next to the values.
    let console = lines::<LogLine>(&archive, LOG)?.into_iter().filter(|line| line.source == LogSource::BrowserConsole);
    values.extend(console.map(|line| ValueLine {
        offset_us: line.offset_us,
        span_id: line.span_id,
        kind: ValueKind::Console,
        name: line.level,
        data_type: "string".to_owned(),
        value: Value::String(line.message),
        truncated: false,
    }));
    if values.len() > MAX_LINES {
        return rule(format!("the report has more than {MAX_LINES} values and console lines"));
    }
    let frames = archive.get(SCREENSHOTS).map(frames).transpose()?.unwrap_or_default();
    check(&run, &mut spans, &values, frames.len())?;
    let definition = definition(&archive)?;
    lines::<FlowLine>(&archive, FLOW)?;
    if let Some(video) = run.videos.iter().find(|video| !video_file(&video.file)) {
        return rule(format!("run.json names the video {:?}, which is not the name of a video of a report", video.file));
    }
    if let Some((_, video)) = run.videos.iter().enumerate().find(|(number, video)| run.videos[..*number].iter().any(|before| before.file == video.file)) {
        return rule(format!("run.json names the video {:?} twice", video.file));
    }
    let mut artifacts = Vec::new();
    for (number, video) in run.videos.iter().enumerate() {
        let Some(data) = archive.remove(&format!("{VIDEOS}{}", video.file)) else {
            return rule(format!("run.json names the video {:?}, which the report does not hold", video.file));
        };
        // At most 111 names are allowed, so the place fits.
        let number = i16::try_from(number).unwrap_or(i16::MAX);
        artifacts.push(Artifact { kind: ArtifactKind::Video, content_type: "video/webm", start_offset_us: Some(video.start_us), number, file_name: Some(video.file.clone()), sha256: Sha256::digest(&data).into(), data });
    }
    // A runtime that does not write `videos` keeps the video of its first page only.
    if run.videos.is_empty()
        && let Some(data) = archive.remove(&format!("{VIDEOS}{FIRST_VIDEO}"))
    {
        artifacts.push(Artifact { kind: ArtifactKind::Video, content_type: "video/webm", start_offset_us: None, number: 0, file_name: Some(FIRST_VIDEO.to_owned()), sha256: Sha256::digest(&data).into(), data });
    }
    for (path, kind, content_type) in ARTIFACTS {
        if let Some(data) = archive.remove(path) {
            artifacts.push(Artifact { kind, content_type, start_offset_us: None, number: 0, file_name: None, sha256: Sha256::digest(&data).into(), data });
        }
    }
    Ok(Report { manifest, run, spans, values, definition, frames, artifacts })
}

/// Reads a test case file. The bytes are not trusted. The archive of the answer is the file
/// written again from its entries.
pub fn read_testcase(bytes: &[u8], limits: &Limits) -> Result<(TestcaseManifest, Definition), Invalid> {
    let archive = Archive::read(bytes, limits)?;
    if archive.kind() != Kind::Testcase {
        return Err(Invalid::NotATestcase);
    }
    archive.verify()?;
    Ok((archive.testcase_manifest()?, stored(&archive)?))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use uuid::Uuid;

    use super::*;

    /// The report of the fixtures of the runtime repository, which is checked out next to this one.
    fn fixture() -> Vec<u8> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login_timeout.report.alyvix");
        std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    /// The fixture with one entry replaced, sealed again so that only the new content is wrong.
    fn with_entry(path: &str, data: &str) -> Vec<u8> {
        let mut archive = Archive::read(&fixture(), &Limits::default()).unwrap();
        archive.insert(path, data.as_bytes().to_vec()).unwrap();
        archive.seal().unwrap();
        archive.to_bytes().unwrap()
    }

    fn refused(bytes: &[u8]) -> String {
        read(bytes, &Limits::default()).expect_err("the report is refused").to_string()
    }

    /// The way of a run is stored as it is, as an artifact of the run; a line that is not a step
    /// of the flow refuses the report.
    #[test]
    fn the_way_of_a_run_is_an_artifact_and_its_lines_are_checked() {
        let first = r#"{"ref":{"graph":"main","node":"n1"},"iteration":[],"start_offset_us":310000,"unmeasured_us":1500000,"wall_us":100,"status":"ok"}"#;
        let inside = r#"{"ref":{"graph":"f","node":"a"},"call_stack":[{"graph":"main","node":"n2"}],"iteration":[2,"b"],"start_offset_us":312000,"span_id":4}"#;
        let flow = format!("{first}\n{inside}\n");
        let report = read(&with_entry("flow.jsonl", &flow), &Limits::default()).unwrap();
        assert_eq!(report.spans.len(), 7);
        let stored: Vec<_> = report.artifacts.iter().filter(|artifact| artifact.kind == ArtifactKind::Flow).collect();
        assert_eq!(stored.len(), 1);
        assert_eq!((stored[0].content_type, stored[0].data.as_slice()), ("application/x-ndjson", flow.as_bytes()));
        // A report of an older runtime has no way, and no artifact for it.
        assert!(read(&fixture(), &Limits::default()).unwrap().artifacts.iter().all(|artifact| artifact.kind != ArtifactKind::Flow));

        for (line, why) in [
            (first.replace(r#""status":"ok""#, r#""status":"warning""#), "unknown variant"),
            (first.replace(r#""wall_us":100"#, r#""surprise":1"#), "unknown field"),
            (first.replace(r#""node":"n1""#, r#""group":"g1""#), "unknown field"),
            (first.replace(r#""start_offset_us":310000,"#, ""), "missing field"),
        ] {
            let refusal = refused(&with_entry("flow.jsonl", &line));
            assert!(refusal.contains("flow.jsonl") && refusal.contains(why), "{refusal}");
        }
    }

    /// Every video that `run.json` names is kept, in its order, with its name and its start; a
    /// video that `run.json` names and the report does not hold, a name that is not one of a
    /// video and a name given twice refuse the report.
    #[test]
    fn every_video_is_kept_with_its_name_and_its_start() {
        let run_with = |videos: &str| {
            let archive = Archive::read(&fixture(), &Limits::default()).unwrap();
            let mut run: Value = serde_json::from_slice(archive.get(RUN).unwrap()).unwrap();
            run["videos"] = serde_json::from_str(videos).unwrap();
            run.to_string()
        };
        let mut archive = Archive::read(&with_entry(RUN, &run_with(r#"[{"file":"video.webm","start_us":1500000},{"file":"video-2.webm","start_us":4000000}]"#)), &Limits::default()).unwrap();
        archive.insert("artifacts/video.webm", b"video".to_vec()).unwrap();
        assert!(refused(&archive.to_bytes().unwrap()).contains(r#"names the video "video-2.webm""#));
        archive.insert("artifacts/video-2.webm", b"second".to_vec()).unwrap();
        archive.insert("artifacts/network.har", b"{}".to_vec()).unwrap();
        archive.seal().unwrap();
        let report = read(&archive.to_bytes().unwrap(), &Limits::default()).unwrap();
        let kept: Vec<_> = report.artifacts.iter().map(|artifact| (artifact.kind, artifact.number, artifact.file_name.as_deref(), artifact.start_offset_us, artifact.data.len())).collect();
        assert_eq!(
            kept,
            [(ArtifactKind::Video, 0, Some("video.webm"), Some(1_500_000), 5), (ArtifactKind::Video, 1, Some("video-2.webm"), Some(4_000_000), 6), (ArtifactKind::NetworkLog, 0, None, None, 2), (ArtifactKind::Log, 0, None, None, report.artifacts[3].data.len())]
        );

        for (videos, why) in [
            (r#"[{"file":"video.webm","start_us":-1}]"#, "invalid value"),
            (r#"[{"file":"video.webm"}]"#, "missing field"),
            (r#"[{"file":"video.webm","start_us":0,"more":1}]"#, "unknown field"),
            (r#"[{"file":"../run.json","start_us":0}]"#, "not the name of a video"),
            (r#"[{"file":"video-123.webm","start_us":0}]"#, "not the name of a video"),
            (r#"[{"file":"video.webm","start_us":0},{"file":"video.webm","start_us":1}]"#, "twice"),
        ] {
            let refusal = refused(&with_entry(RUN, &run_with(videos)));
            assert!(refusal.contains(why), "{refusal}");
        }
    }

    #[test]
    fn the_report_of_the_fixtures_becomes_rows() {
        let report = read(&fixture(), &Limits::default()).unwrap();
        assert_eq!(report.manifest.run_id, Uuid::parse_str("019ae5c9-11d0-7a44-8c3e-5b6c7d8e9f10").unwrap());
        let run = &report.run;
        assert_eq!((run.testcase_name.as_str(), run.platform, run.trigger, run.exit, run.state), ("portal_login", Platform::Linux, ReportTrigger::Manual, RunExit::Failed, 3));
        assert_eq!((run.duration_us, run.utc_offset_minutes, run.arguments.get("password")), (10_412_000, 60, Some(&json!("***"))));
        let browser = run.browser.as_ref().unwrap();
        assert_eq!((browser.engine, browser.viewport.width, browser.viewport.height), (BrowserEngine::Chromium, 1280, 800));

        assert_eq!(report.spans.len(), 7);
        let timed_out = &report.spans[3];
        assert_eq!((timed_out.span_id, timed_out.parent_span_id, timed_out.kind, timed_out.status), (4, Some(3), SpanKind::Node, SpanStatus::TimedOut));
        assert_eq!((timed_out.reference.item_ref().as_str(), timed_out.duration_us, timed_out.timeout_ms), ("main/node/n2", Some(10_000_000), Some(10_000.0)));
        // A text stays an attribute; the frame of the failure is the first of the store.
        assert_eq!((timed_out.attributes.get("url"), timed_out.screenshots.on_failure), (Some(&json!("https://example.com/login")), Some(0)));
        let not_executed = &report.spans[4];
        assert_eq!((not_executed.status, not_executed.duration_us, not_executed.timing_source), (SpanStatus::NotExecuted, None, None));
        assert_eq!((report.spans[0].reference.item_ref().as_str(), report.spans[2].reference.item_ref().as_str()), ("", "main/group/g1"));

        assert_eq!(report.values.len(), 1);
        assert_eq!((report.values[0].kind, report.values[0].name.as_str(), report.values[0].data_type.as_str()), (ValueKind::Variable, "order_total", "float"));

        // The frames of the store, and the first one is a key frame that names no base.
        assert!(!report.frames.is_empty());
        let first = &report.frames[0];
        assert_eq!((first.kind, first.base, first.sha256), (BlobKind::KeyFrame, None, <[u8; 32]>::from(Sha256::digest(&first.data))));

        // The test case inside the report is a test case file again, with the hashes of the report.
        let testcase = Archive::read(&report.definition.archive, &Limits::default()).unwrap();
        testcase.verify().unwrap();
        let manifest = testcase.testcase_manifest().unwrap();
        assert_eq!((manifest.testcase_id, manifest.logic_sha256, manifest.content_sha256), (report.manifest.testcase_id, report.manifest.logic_sha256, report.manifest.content_sha256));
        assert!(report.definition.graph["testcase"].is_object() && report.definition.required_capabilities.contains(&"browser".to_owned()));
    }

    #[test]
    fn numbers_among_the_attributes_become_metrics_and_console_lines_become_values() {
        let span = r#"{"span_id":1,"parent_span_id":null,"kind":"run","ref":{},"name":"n","iteration":[2,"b"],"start_offset_us":0,"wall_us":5,"duration_us":5,"timing_source":"browser","status":"ok","attributes":{"ttfb":12.5,"url":"https://example.com","cached":true}}"#;
        let log = "{\"offset_us\":3,\"source\":\"browser_console\",\"level\":\"error\",\"message\":\"boom\",\"span_id\":1}\n{\"offset_us\":4,\"source\":\"runtime\",\"level\":\"info\",\"message\":\"kept out\"}\n";
        let mut archive = Archive::read(&with_entry("spans.jsonl", span), &Limits::default()).unwrap();
        archive.insert("log.jsonl", log.as_bytes().to_vec()).unwrap();
        archive.remove("values.jsonl");
        archive.remove("screenshots/run.axs");
        let mut report = read(&archive.to_bytes().unwrap(), &Limits::default()).unwrap();

        let span = report.spans.remove(0);
        assert_eq!(span.metrics, [("ttfb".to_owned(), 12.5)]);
        assert_eq!((span.attributes.len(), span.attributes.get("cached")), (2, Some(&json!(true))));
        assert_eq!(span.iteration.into_iter().map(LoopKey::into_text).collect::<Vec<String>>(), ["2", "b"]);
        assert_eq!(report.values.len(), 1);
        let line = &report.values[0];
        assert_eq!((line.kind, line.name.as_str(), &line.value, line.span_id, line.offset_us), (ValueKind::Console, "error", &json!("boom"), Some(1), 3));
        // The whole log is kept as it is, the lines of the runtime too.
        assert!(report.frames.is_empty());
        assert_eq!(report.artifacts.iter().map(|artifact| (artifact.kind, artifact.data.as_slice())).collect::<Vec<_>>(), [(ArtifactKind::Log, log.as_bytes())]);
    }

    #[test]
    fn a_zero_character_in_a_text_becomes_one_that_the_database_stores() {
        let log = r#"{"offset_us":3,"source":"browser_console","level":"error","message":"a\u0000b \\u0000 \\\u0000"}"#;
        let report = read(&with_entry("log.jsonl", log), &Limits::default()).unwrap();
        assert_eq!(report.values.last().unwrap().value, json!("a\u{fffd}b \\u0000 \\\u{fffd}"));
        // A text without one is not copied, and a backslash at the end is not read past.
        assert!(matches!(without_zero_characters(br#"{"a":"\\"}"#), Cow::Borrowed(_)));
        assert_eq!(without_zero_characters(br"\u0000\").as_ref(), br"\ufffd\");
    }

    #[test]
    fn a_report_that_breaks_a_rule_is_refused_with_a_message_about_the_file() {
        let span = |rest: &str| format!(r#"{{"span_id":1,"parent_span_id":null,"kind":"run","ref":{{}},"name":"n","iteration":[],"start_offset_us":0,"wall_us":5,"duration_us":5,"timing_source":"wall","status":"ok"{rest}}}"#);
        let child = |number: i32, parent: i32| format!(r#"{{"span_id":{number},"parent_span_id":{parent},"kind":"node","ref":{{}},"name":"n","iteration":[],"status":"not_executed"}}"#);
        let cases = [
            (with_entry("spans.jsonl", ""), "no span"),
            (with_entry("spans.jsonl", &format!("{}\n{}", span(""), child(2, 3))), "span 2 has no parent"),
            (with_entry("spans.jsonl", &format!("{}\n{}\n{}", span(""), child(2, 1), child(2, 1))), "span 2 is in the report twice"),
            (with_entry("spans.jsonl", &span("").replace(r#""duration_us":5,"#, "")), "was executed and has no times"),
            (with_entry("spans.jsonl", &span(r#","screenshots":{"on_failure":99}"#)), "names a screenshot"),
            (with_entry("spans.jsonl", &span(r#","attributes":{"deep":{"a":1}}"#)), "attribute \"deep\""),
            (with_entry("spans.jsonl", &span("").replace(r#""wall_us":5"#, r#""wall_us":-5"#)), "line 1 of spans.jsonl"),
            (with_entry("spans.jsonl", &span(r#","surprise":1"#)), "unknown field"),
            (with_entry("values.jsonl", r#"{"offset_us":1,"span_id":42,"kind":"variable","name":"x","type":"string","value":"y"}"#), "a value belongs to a span"),
            (with_entry("run.json", "{}"), "run.json"),
            (with_entry("screenshots/run.axs", "not a store"), "screenshots"),
        ];
        // A failure text of any length is cut, and a code that is not a word is replaced.
        let long = with_entry("spans.jsonl", &span(&format!(r#","error_code":"not a word","error_message":"{}""#, "x".repeat(5000))));
        let kept = &read(&long, &Limits::default()).unwrap().spans[0];
        assert_eq!((kept.error_code.as_deref(), kept.error_message.as_ref().map(String::len)), (Some("run_failed"), Some(2000)));
        for (bytes, expected) in cases {
            let message = refused(&bytes);
            assert!(message.contains(expected), "{expected}: {message}");
        }
        // The file itself: cut, a test case, or changed after its hashes were written.
        assert!(matches!(read(&fixture()[..200], &Limits::default()), Err(Invalid::Archive(_))));
        let report = read(&fixture(), &Limits::default()).unwrap();
        assert!(refused(&report.definition.archive).contains("a test case, not a report"));
        let mut changed = Archive::read(&fixture(), &Limits::default()).unwrap();
        changed.insert("testcase/testcase.json", b"{}".to_vec()).unwrap();
        assert!(matches!(read(&changed.to_bytes().unwrap(), &Limits::default()), Err(Invalid::Archive(_))));
    }

    #[test]
    fn pictures_that_would_cost_too_much_to_decode_are_refused_before_any_is_decoded() {
        let refused = |sizes: Vec<(u32, u32)>| pictures_fit(sizes.into_iter()).expect_err("refused").to_string();
        assert!(pictures_fit(vec![(3840, 2160); 900].into_iter()).is_ok());
        assert!(pictures_fit(vec![(1, 1); MAX_PICTURES].into_iter()).is_ok());
        assert!(refused(vec![(1, 1); MAX_PICTURES + 1]).contains("more than 10000 screenshots"));
        assert!(refused(vec![(10_000, 5_001)]).contains("10000 x 5001 pixels, more than 50 megapixels"));
        assert!(refused(vec![(10_000, 5_000); 161]).contains("more than 8000 megapixels together"));
    }

    #[test]
    fn a_test_case_file_is_read_as_the_test_case_inside_a_report() {
        let report = read(&fixture(), &Limits::default()).unwrap();
        let (manifest, definition) = read_testcase(&report.definition.archive, &Limits::default()).unwrap();
        assert_eq!((manifest.testcase_id, manifest.content_sha256), (report.manifest.testcase_id, report.manifest.content_sha256));
        let small = Limits { max_archive_bytes: 100, ..Limits::default() };
        assert!(matches!(read_testcase(&report.definition.archive, &small), Err(Invalid::Archive(_))));
        assert_eq!((definition.archive, definition.graph, definition.required_capabilities), (report.definition.archive, report.definition.graph, report.definition.required_capabilities));
        assert!(matches!(read_testcase(&fixture(), &Limits::default()), Err(Invalid::NotATestcase)));
    }

    /// A test case that needs a browser needs the engine of its settings too; a test case without
    /// browser nodes needs no engine.
    #[test]
    fn a_test_case_that_needs_a_browser_needs_the_engine_of_its_settings() {
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives");
        let archive = |name: &str| Archive::read(&std::fs::read(folder.join(name)).unwrap(), &Limits::default()).unwrap();
        let with_engine = |engine: &str| {
            let mut testcase = archive("portal_login.alyvix");
            let mut definition: Value = serde_json::from_slice(testcase.get("testcase.json").unwrap()).unwrap();
            definition["settings"]["browser"]["engine"] = json!(engine);
            testcase.insert("testcase.json", serde_json::to_vec(&definition).unwrap()).unwrap();
            testcase.seal().unwrap();
            stored(&testcase).unwrap().required_capabilities
        };
        for engine in ["chromium", "firefox", "webkit"] {
            assert_eq!(with_engine(engine), ["browser".to_owned(), format!("browser:{engine}")]);
        }
        assert_eq!(with_engine("opera"), ["browser"]);
        assert!(stored(&archive("minimal.alyvix")).unwrap().required_capabilities.is_empty());
    }
}
