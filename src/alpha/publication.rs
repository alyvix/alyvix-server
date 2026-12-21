// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a stored run sends to the channels of its tenant: a trace and a gauge for each measure to
//! the OpenTelemetry channels, and version 2 of the line protocol to the NATS channels.
//!
//! The run is read back from the database after the commit, so a run with a report and a run
//! without one are published the same way. A measure is a span with an item (`item_ref`): the
//! span of the run is not one. The arguments, the values, the attributes of a span that are text
//! and the screenshots never leave the server.

use std::collections::HashMap;

use chrono::{DateTime, Datelike, TimeDelta, Utc};
use opentelemetry::trace::{Span as _, Status, TraceContextExt, Tracer, TracerProvider as _};
use opentelemetry::{Context, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{Gauge, Metric, NumberDataPoint, metric, number_data_point};
use sea_orm::{ActiveEnum, ConnectionTrait, DbErr, EntityTrait, QuerySelect};
use uuid::Uuid;

use crate::alpha::api::PREFIX;
use crate::alpha::entities::enums::{RunExit, SpanStatus};
use crate::alpha::entities::testcases;
use crate::alpha::repositories::runs::{self, Run, RunSpan};
use crate::entities::tenants;
use crate::integrations::otel::{self, OtelChannel, OtelExporter};

/// The measurement of every line of version 2. A line of version 1 is named after its test case.
pub const MEASUREMENT_V2: &str = "alyvix_measure";
/// The gauge of the duration of a measure, in milliseconds.
pub const DURATION_GAUGE: &str = "alyvix.measure.duration";
/// The meter of the gauges.
const METER: &str = "alyvix";

/// A run as the database holds it after the commit, with the names that the channels show.
pub struct StoredRun {
    pub run: Run,
    /// By number, so a parent comes before its children.
    pub spans: Vec<RunSpan>,
    /// The name that the test case has when the run is published.
    pub testcase: String,
    pub tenant: String,
}

/// `at` plus `us` microseconds; `None` out of the calendar.
/// `at` plus `us` microseconds, when every system can carry the result as a time of its own: a
/// report claims its times, and Windows has none before 1601 or after the year 30828.
fn plus(at: DateTime<Utc>, us: i64) -> Option<DateTime<Utc>> {
    at.checked_add_signed(TimeDelta::microseconds(us)).filter(|time| (1970..=9999).contains(&time.year()))
}

/// A text as one segment of a path: every byte but letters, digits and `-._~` is percent-encoded.
fn path_segment(text: &str) -> String {
    text.bytes().map(|byte| if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) { char::from(byte).to_string() } else { format!("%{byte:02X}") }).collect()
}

/// The numbers of a span by name.
fn metrics(span: &RunSpan) -> impl Iterator<Item = (&String, f64)> {
    span.metrics.as_object().into_iter().flatten().filter_map(|(name, value)| value.as_f64().map(|number| (name, number)))
}

impl StoredRun {
    /// A run of the tenant. `None`: no such run.
    pub async fn read(db: &impl ConnectionTrait, tenant_id: i32, run_id: Uuid) -> Result<Option<Self>, DbErr> {
        let Some(run) = runs::find(db, tenant_id, run_id).await? else {
            return Ok(None);
        };
        // shortcut: every span of the run is in memory at once, as when it was stored; read them in pages when runs have very many spans.
        let spans = runs::spans(db, tenant_id, &run, 0, u64::MAX).await?;
        let testcase: Option<String> = testcases::Entity::find_by_id(run.testcase_id).select_only().column(testcases::Column::Name).into_tuple().one(db).await?;
        let tenant: Option<String> = tenants::Entity::find_by_id(tenant_id).select_only().column(tenants::Column::Name).into_tuple().one(db).await?;
        Ok(testcase.zip(tenant).map(|(testcase, tenant)| Self { run, spans, testcase, tenant }))
    }

    /// The spans that are measures.
    fn measures(&self) -> impl Iterator<Item = &RunSpan> {
        self.spans.iter().filter(|span| !span.item_ref.is_empty())
    }

    /// When a span started; `None` for a span that was not executed.
    fn start_of(&self, span: &RunSpan) -> Option<DateTime<Utc>> {
        span.start_offset_us.and_then(|offset| plus(self.run.started_at, offset))
    }

    /// The run in the API of the server, without the address of the server, which has no setting.
    fn api_path(&self) -> String {
        format!("{PREFIX}/{}/runs/{}", path_segment(&self.tenant), self.run.id)
    }
}

/// A tag key, a tag value or a field key of the line protocol: commas, equal signs, spaces and
/// backslashes are escaped. A line break, which the line protocol cannot carry, becomes a space.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' | '\r' => escaped.push_str("\\ "),
            ',' | '=' | ' ' | '\\' => {
                escaped.push('\\');
                escaped.push(character);
            }
            _ => escaped.push(character),
        }
    }
    escaped
}

/// One line of version 2 of the line protocol for each measure of the run:
/// `alyvix_measure,<tags> <fields> <timestamp>`. A measure that was not executed has no duration
/// and no wall time; `run_id` is the field that every line has. The timestamp is the start of the
/// measure in nanoseconds, or the start of the run for a measure that was not executed.
pub fn line_protocol_v2(stored: &StoredRun) -> Vec<String> {
    let run = &stored.run;
    let testcase_id = run.testcase_id.to_string();
    let location = run.location.as_deref().unwrap_or_default();
    stored
        .measures()
        .map(|span| {
            let (iteration, kind, status) = (span.iteration.join("/"), span.kind.to_value(), span.status.to_value());
            // In the order of their keys, as InfluxDB keeps them. The line protocol has no empty
            // tag, so a tag without a value is left out.
            let tags = [
                ("host", run.hostname.as_str()),
                ("item_ref", span.item_ref.as_str()),
                ("iteration", iteration.as_str()),
                ("kind", kind.as_str()),
                ("location", location),
                ("measure", span.name.as_str()),
                ("server_id", run.server_id.as_str()),
                ("status", status.as_str()),
                ("testcase", stored.testcase.as_str()),
                ("testcase_id", testcase_id.as_str()),
            ];
            let mut line = MEASUREMENT_V2.to_owned();
            for (key, value) in tags.into_iter().filter(|(_, value)| !value.is_empty()) {
                line.push_str(&format!(",{key}={}", escape(value)));
            }
            let mut fields: Vec<String> = [("duration_us", span.duration_us), ("wall_us", span.wall_us)].into_iter().filter_map(|(key, value)| value.map(|us| format!("{key}={us}i"))).collect();
            let limits = [("warning_ms", span.warning_ms), ("critical_ms", span.critical_ms), ("timeout_ms", span.timeout_ms)];
            fields.extend(limits.into_iter().filter_map(|(key, value)| value.map(|ms| format!("{key}={ms}"))));
            fields.extend(metrics(span).map(|(name, value)| format!("metric.{}={value}", escape(name))));
            fields.push(format!("run_id=\"{}\"", run.id));
            line.push(' ');
            line.push_str(&fields.join(","));
            // A time out of the range of the line protocol is left out: the consumer then gives the line its own.
            if let Some(nanoseconds) = stored.start_of(span).unwrap_or(run.started_at).timestamp_nanos_opt() {
                line.push_str(&format!(" {nanoseconds}"));
            }
            line
        })
        .collect()
}

/// The attributes of the span of a run, the root of its trace.
fn run_attributes(stored: &StoredRun) -> Vec<KeyValue> {
    let run = &stored.run;
    let mut attributes = vec![
        KeyValue::new("testcase", stored.testcase.clone()),
        KeyValue::new("testcase_id", run.testcase_id.to_string()),
        KeyValue::new("tenant", stored.tenant.clone()),
        KeyValue::new("run_id", run.id.to_string()),
        KeyValue::new("run_path", stored.api_path()),
        KeyValue::new("server_id", run.server_id.clone()),
        KeyValue::new("host", run.hostname.clone()),
        KeyValue::new("trigger", run.trigger.to_value()),
        KeyValue::new("exit", run.exit.to_value()),
        KeyValue::new("state", i64::from(run.state)),
    ];
    attributes.extend(run.location.clone().map(|location| KeyValue::new("location", location)));
    attributes.extend(run.error_code.clone().map(|code| KeyValue::new("error_code", code)));
    attributes
}

/// The attributes of the span of a measure: numbers and the words of the server, never a text of
/// the report but its name.
fn span_attributes(span: &RunSpan) -> Vec<KeyValue> {
    let mut attributes = vec![KeyValue::new("kind", span.kind.to_value()), KeyValue::new("item_ref", span.item_ref.clone()), KeyValue::new("status", span.status.to_value())];
    if !span.iteration.is_empty() {
        attributes.push(KeyValue::new("iteration", span.iteration.join("/")));
    }
    attributes.extend([("duration_us", span.duration_us), ("wall_us", span.wall_us)].into_iter().filter_map(|(key, value)| value.map(|us| KeyValue::new(key, us))));
    attributes.extend([("warning_ms", span.warning_ms), ("critical_ms", span.critical_ms), ("timeout_ms", span.timeout_ms)].into_iter().filter_map(|(key, value)| value.map(|ms| KeyValue::new(key, ms))));
    attributes.extend(span.timing_source.map(|source| KeyValue::new("timing_source", source.to_value())));
    attributes.extend(span.error_code.clone().map(|code| KeyValue::new("error_code", code)));
    attributes.extend(metrics(span).map(|(name, value)| KeyValue::new(format!("metric.{name}"), value)));
    attributes
}

/// The trace of a run: a root span for the run, and under it a span for each span of the run that
/// was executed, with its real times and its real parent. A span that was not executed has no
/// times and is left out.
pub fn record_trace<T: Tracer>(tracer: &T, stored: &StoredRun)
where
    T::Span: Send + Sync + 'static,
{
    let run = &stored.run;
    let Some(started_at) = plus(run.started_at, 0) else {
        return;
    };
    let mut root = tracer.span_builder(stored.testcase.clone()).with_start_time(started_at).with_attributes(run_attributes(stored)).start(tracer);
    if run.exit == RunExit::Failed {
        root.set_status(Status::error(run.error_message.clone().unwrap_or_default()));
    }
    root.end_with_timestamp(plus(started_at, run.duration_us).unwrap_or(started_at).into());
    let root = Context::new().with_span(root);
    // The context of each span by number. The span of the run is the root itself, and a span that
    // was not executed lends the one of its parent.
    let mut contexts: HashMap<i32, Context> = HashMap::with_capacity(stored.spans.len());
    for span in &stored.spans {
        let parent = span.parent_span_id.and_then(|id| contexts.get(&id)).unwrap_or(&root).clone();
        let (Some(_), Some(start), Some(wall_us)) =
            (span.parent_span_id, stored.start_of(span).and_then(|start| plus(start, 0)), span.wall_us)
        else {
            contexts.insert(span.span_id, parent);
            continue;
        };
        let mut measure = tracer.span_builder(span.name.clone()).with_start_time(start).with_attributes(span_attributes(span)).start_with_context(tracer, &parent);
        if matches!(span.status, SpanStatus::Failed | SpanStatus::TimedOut) {
            measure.set_status(Status::error(span.error_message.clone().unwrap_or_default()));
        }
        measure.end_with_timestamp(plus(start, wall_us).unwrap_or(start).into());
        contexts.insert(span.span_id, parent.with_span(measure));
    }
}

/// A point of the duration gauge for each measure that was executed, at the moment when the
/// measure started: the time of its line of the line protocol. A measure that was not executed
/// has no duration, and no point.
pub fn duration_points(stored: &StoredRun) -> Vec<NumberDataPoint> {
    let run = &stored.run;
    stored
        .measures()
        .filter_map(|span| {
            let duration_us = span.duration_us?;
            let mut attributes = vec![
                ("measure", span.name.clone()),
                ("item_ref", span.item_ref.clone()),
                ("testcase", stored.testcase.clone()),
                ("testcase_id", run.testcase_id.to_string()),
                ("tenant", stored.tenant.clone()),
                ("status", span.status.to_value()),
            ];
            attributes.extend(run.location.clone().map(|location| ("location", location)));
            if !span.iteration.is_empty() {
                attributes.push(("iteration", span.iteration.join("/")));
            }
            // Zero is the "unknown" of OTLP, for a time that has no place in the 64 bits of a point.
            let time_unix_nano = stored.start_of(span).unwrap_or(run.started_at).timestamp_nanos_opt().and_then(|nanoseconds| u64::try_from(nanoseconds).ok()).unwrap_or_default();
            Some(NumberDataPoint {
                attributes: attributes.into_iter().map(|(key, value)| otel::text_attribute(key, value)).collect(),
                time_unix_nano,
                value: Some(number_data_point::Value::AsDouble(duration_us as f64 / 1000.0)),
                ..Default::default()
            })
        })
        .collect()
}

/// Sends a run to an OpenTelemetry channel: its trace through the batch processor of the channel,
/// which sends it on its own thread, and its gauge at once. A failure is logged once for the run.
pub async fn export(otel: &OtelExporter, channel: &OtelChannel, stored: &StoredRun) {
    let result = async {
        record_trace(&otel.provider(channel).await?.tracer(channel.service_name.clone()), stored);
        let data_points = duration_points(stored);
        if data_points.is_empty() {
            return Ok(());
        }
        let gauge = Metric {
            name: DURATION_GAUGE.to_owned(),
            description: "The duration of a measure of a run".to_owned(),
            unit: "ms".to_owned(),
            data: Some(metric::Data::Gauge(Gauge { data_points })),
            ..Default::default()
        };
        otel.send_metric(channel, METER, gauge).await
    }
    .await;
    if let Err(err) = result {
        tracing::error!("Unable to send the run {} on OTEL channel {}: {err:#}", stored.run.id, channel.id);
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use opentelemetry::Value;
    use opentelemetry::trace::SpanId;
    use opentelemetry_proto::tonic::common::v1::any_value;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use serde_json::json;

    use super::*;
    use crate::alpha::entities::enums::{RunTrigger, SpanKind, TimingSource};

    const RUN_ID: &str = "019ae5c9-11d0-7a44-8c3e-5b6c7d8e9f10";

    #[test]
    fn a_time_that_a_system_cannot_carry_is_not_sent() {
        let now = Utc::now();
        assert_eq!(plus(now, 0), Some(now));
        for claimed in [DateTime::<Utc>::MAX_UTC, DateTime::<Utc>::MIN_UTC, Utc.with_ymd_and_hms(1969, 12, 31, 0, 0, 0).unwrap()] {
            assert_eq!(plus(claimed, 0), None, "{claimed}");
        }
        assert_eq!(plus(Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59).unwrap(), 2_000_000), None);
    }
    const TESTCASE_ID: &str = "019ae5c9-0000-7000-8000-000000000001";

    fn span(span_id: i32, parent_span_id: Option<i32>, kind: SpanKind, item_ref: &str, name: &str, times: Option<(i64, i64, i64)>, status: SpanStatus) -> RunSpan {
        RunSpan {
            span_id,
            parent_span_id,
            kind,
            graph_ref: None,
            item_ref: item_ref.to_owned(),
            name: name.to_owned(),
            iteration: Vec::new(),
            start_offset_us: times.map(|(offset, _, _)| offset),
            wall_us: times.map(|(_, wall, _)| wall),
            duration_us: times.map(|(_, _, duration)| duration),
            timing_source: times.map(|_| TimingSource::Wall),
            status,
            warning_ms: None,
            critical_ms: None,
            timeout_ms: None,
            error_code: None,
            error_message: None,
            attributes: None,
            metrics: json!({}),
            screenshots: Vec::new(),
        }
    }

    /// A run like the one of the fixtures of the runtime, with a measure in a loop whose name needs
    /// escaping, a metric, a text attribute that must not leave, and a run without a report.
    fn fixed_run() -> StoredRun {
        let run = Run {
            id: Uuid::parse_str(RUN_ID).unwrap(),
            testcase_id: Uuid::parse_str(TESTCASE_ID).unwrap(),
            revision_id: Uuid::nil(),
            schedule_id: Some(7),
            trigger: RunTrigger::Schedule,
            server_id: "server-1".to_owned(),
            hostname: "monitor01".to_owned(),
            runner_id: Some(3),
            location: Some("rome".to_owned()),
            runner_identity: Some("alyvix".to_owned()),
            started_at: Utc.with_ymd_and_hms(2026, 12, 3, 8, 20, 0).unwrap(),
            utc_offset_minutes: 60,
            duration_us: 10_412_000,
            exit: RunExit::Failed,
            state: 3,
            error_code: Some("web_timeout".to_owned()),
            error_message: Some("The page did not finish loading within 10 seconds.".to_owned()),
            arguments: json!({"base_url": "https://example.com", "password": "***"}),
            runtime_version: Some("0.1.0".to_owned()),
            platform: None,
            browser: None,
            browser_version: None,
            viewport_width: None,
            viewport_height: None,
            scale_factor: None,
        };
        let mut timed_out = span(4, Some(3), SpanKind::Node, "main/node/n2", "open_login", Some((312_000, 10_001_000, 10_000_000)), SpanStatus::TimedOut);
        (timed_out.warning_ms, timed_out.critical_ms, timed_out.timeout_ms) = (Some(2000.0), Some(4000.0), Some(10000.0));
        (timed_out.error_code, timed_out.error_message) = (Some("web_timeout".to_owned()), Some("The page did not finish loading within 10 seconds.".to_owned()));
        timed_out.attributes = Some(json!({"url": "https://example.com/login?token=hidden"}));
        timed_out.metrics = json!({"ttfb": 12.5});
        let mut looped = span(8, Some(2), SpanKind::Detail, "main/node/n4/detail/a,b=c", "say \"hi\", to\\all\nnow", Some((400_000, 2_000, 1_500)), SpanStatus::Warning);
        looped.iteration = vec!["2".to_owned(), "b".to_owned()];
        StoredRun {
            run,
            spans: vec![
                span(1, None, SpanKind::Run, "", "portal_login", Some((0, 10_412_000, 10_412_000)), SpanStatus::Failed),
                span(2, Some(1), SpanKind::Graph, "main", "main", Some((310_000, 10_004_000, 10_004_000)), SpanStatus::Failed),
                span(3, Some(2), SpanKind::Group, "main/group/g1", "Login", Some((312_000, 10_001_000, 10_001_000)), SpanStatus::Failed),
                timed_out,
                span(5, Some(3), SpanKind::Node, "main/node/n3", "fill Password", None, SpanStatus::NotExecuted),
                looped,
            ],
            testcase: "portal login".to_owned(),
            tenant: "our tenant".to_owned(),
        }
    }

    /// 2026-12-03T08:20:00Z in nanoseconds, the start of the run.
    const START_NS: i64 = 1_796_286_000_000_000_000;

    #[test]
    fn version_2_has_a_line_for_each_measure_with_its_tags_its_fields_and_its_time() {
        let stored = fixed_run();
        let tags = |rest: &str| format!("alyvix_measure,host=monitor01,{rest},server_id=server-1");
        let tail = format!("testcase=portal\\ login,testcase_id={TESTCASE_ID}");
        assert_eq!(
            line_protocol_v2(&stored),
            [
                format!("{},status=failed,{tail} duration_us=10004000i,wall_us=10004000i,run_id=\"{RUN_ID}\" {}", tags("item_ref=main,kind=graph,location=rome,measure=main"), START_NS + 310_000_000),
                format!("{},status=failed,{tail} duration_us=10001000i,wall_us=10001000i,run_id=\"{RUN_ID}\" {}", tags("item_ref=main/group/g1,kind=group,location=rome,measure=Login"), START_NS + 312_000_000),
                format!(
                    "{},status=timed_out,{tail} duration_us=10000000i,wall_us=10001000i,warning_ms=2000,critical_ms=4000,timeout_ms=10000,metric.ttfb=12.5,run_id=\"{RUN_ID}\" {}",
                    tags("item_ref=main/node/n2,kind=node,location=rome,measure=open_login"),
                    START_NS + 312_000_000
                ),
                // Not executed: the status tag, no duration, and the start of the run.
                format!("{},status=not_executed,{tail} run_id=\"{RUN_ID}\" {START_NS}", tags("item_ref=main/node/n3,kind=node,location=rome,measure=fill\\ Password")),
                format!(
                    "{},status=warning,{tail} duration_us=1500i,wall_us=2000i,run_id=\"{RUN_ID}\" {}",
                    tags("item_ref=main/node/n4/detail/a\\,b\\=c,iteration=2/b,kind=detail,location=rome,measure=say\\ \"hi\"\\,\\ to\\\\all\\ now"),
                    START_NS + 400_000_000
                ),
            ]
        );
        // A run with no location and no measure; the span of the run alone is not a measure.
        let mut bare = fixed_run();
        bare.run.location = None;
        bare.spans.truncate(2);
        assert_eq!(line_protocol_v2(&bare), [format!("alyvix_measure,host=monitor01,item_ref=main,kind=graph,measure=main,server_id=server-1,status=failed,{tail} duration_us=10004000i,wall_us=10004000i,run_id=\"{RUN_ID}\" {}", START_NS + 310_000_000)]);
        bare.spans.clear();
        assert!(line_protocol_v2(&bare).is_empty());
    }

    fn value_of<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a Value> {
        attributes.iter().find(|attribute| attribute.key.as_str() == key).map(|attribute| &attribute.value)
    }

    #[test]
    fn the_trace_follows_the_span_tree_with_its_times_and_sends_nothing_that_is_text_of_the_report() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        let stored = fixed_run();
        record_trace(&provider.tracer("test"), &stored);
        provider.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        let by_name = |name: &str| spans.iter().find(|span| span.name == name).unwrap_or_else(|| panic!("no span {name}"));

        // The run, its graph, its group, the node that timed out and the detail: the node that was
        // not executed is left out.
        assert_eq!(spans.len(), 5);
        assert!(spans.iter().all(|span| span.span_context.trace_id() == spans[0].span_context.trace_id()));
        let (root, graph, group, node) = (by_name("portal login"), by_name("main"), by_name("Login"), by_name("open_login"));
        let detail = by_name("say \"hi\", to\\all\nnow");
        assert_eq!(root.parent_span_id, SpanId::INVALID);
        assert_eq!((graph.parent_span_id, group.parent_span_id, node.parent_span_id), (root.span_context.span_id(), graph.span_context.span_id(), group.span_context.span_id()));
        assert_eq!(detail.parent_span_id, graph.span_context.span_id());

        let at = |us: i64| std::time::SystemTime::from(stored.run.started_at + TimeDelta::microseconds(us));
        assert_eq!((root.start_time, root.end_time), (at(0), at(10_412_000)));
        assert_eq!((node.start_time, node.end_time), (at(312_000), at(312_000 + 10_001_000)));
        assert_eq!(node.status, Status::error("The page did not finish loading within 10 seconds."));
        assert_eq!((root.status.clone(), detail.status.clone()), (Status::error("The page did not finish loading within 10 seconds."), Status::Unset));

        let run_path = format!("/alpha/v1/our%20tenant/runs/{RUN_ID}");
        let expected = [
            ("testcase", Value::from("portal login")),
            ("testcase_id", Value::from(TESTCASE_ID)),
            ("tenant", Value::from("our tenant")),
            ("location", Value::from("rome")),
            ("run_id", Value::from(RUN_ID)),
            ("run_path", Value::from(run_path)),
            ("server_id", Value::from("server-1")),
            ("host", Value::from("monitor01")),
            ("trigger", Value::from("schedule")),
            ("exit", Value::from("failed")),
            ("state", Value::I64(3)),
            ("error_code", Value::from("web_timeout")),
        ];
        for (key, value) in expected {
            assert_eq!(value_of(&root.attributes, key), Some(&value), "{key}");
        }
        let node_expected = [
            ("kind", Value::from("node")),
            ("item_ref", Value::from("main/node/n2")),
            ("status", Value::from("timed_out")),
            ("duration_us", Value::I64(10_000_000)),
            ("wall_us", Value::I64(10_001_000)),
            ("warning_ms", Value::F64(2000.0)),
            ("timeout_ms", Value::F64(10000.0)),
            ("timing_source", Value::from("wall")),
            ("metric.ttfb", Value::F64(12.5)),
        ];
        for (key, value) in node_expected {
            assert_eq!(value_of(&node.attributes, key), Some(&value), "{key}");
        }
        assert_eq!(value_of(&detail.attributes, "iteration"), Some(&Value::from("2/b")));
        // No text of the report but the names: the attribute that is a text, the arguments.
        let sent = format!("{spans:?}");
        assert!(!sent.contains("example.com") && !sent.contains("***"), "{sent}");
        assert!(spans.iter().flat_map(|span| span.attributes.iter()).all(|attribute| !["url", "base_url", "password"].contains(&attribute.key.as_str())));
    }

    /// The scores of a step of vision are metrics whose names have a dot (`score.<component>`):
    /// they leave as they are, in the line protocol (which NATS sends) and in the trace.
    #[test]
    fn metric_names_with_a_dot_leave_as_they_are() {
        let mut stored = fixed_run();
        stored.spans[3].metrics = json!({"score": 0.92, "threshold": 0.8, "score.c1": 0.95});
        let line = line_protocol_v2(&stored).into_iter().find(|line| line.contains("measure=open_login")).unwrap();
        assert!(line.contains(",metric.score=0.92,metric.score.c1=0.95,metric.threshold=0.8,run_id="), "{line}");
        let attributes = span_attributes(&stored.spans[3]);
        for (key, value) in [("metric.score", 0.92), ("metric.score.c1", 0.95), ("metric.threshold", 0.8)] {
            assert_eq!(value_of(&attributes, key), Some(&Value::F64(value)), "{key}");
        }
    }

    #[test]
    fn a_run_without_a_report_is_a_trace_of_one_span_marked_as_an_error() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        let mut stored = fixed_run();
        stored.spans.clear();
        (stored.run.error_code, stored.run.error_message, stored.run.duration_us) = (Some("no_runner_available".to_owned()), Some("No runner is available.".to_owned()), 0);
        record_trace(&provider.tracer("test"), &stored);
        provider.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!((spans[0].status.clone(), value_of(&spans[0].attributes, "error_code")), (Status::error("No runner is available."), Some(&Value::from("no_runner_available"))));
    }

    #[test]
    fn each_executed_measure_is_a_point_of_the_duration_gauge_at_the_start_of_the_measure() {
        let stored = fixed_run();
        let mut points: Vec<(String, f64, Vec<String>, u64)> = duration_points(&stored)
            .into_iter()
            .map(|point| {
                let text = |attribute: &opentelemetry_proto::tonic::common::v1::KeyValue| match attribute.value.as_ref().and_then(|value| value.value.as_ref()) {
                    Some(any_value::Value::StringValue(value)) => format!("{}={value}", attribute.key),
                    other => panic!("not a text: {other:?}"),
                };
                let mut attributes: Vec<String> = point.attributes.iter().map(text).collect();
                attributes.sort();
                let measure = attributes.iter().find_map(|attribute| attribute.strip_prefix("measure=")).unwrap_or_default().to_owned();
                let Some(number_data_point::Value::AsDouble(value)) = point.value else { panic!("not a double: {:?}", point.value) };
                (measure, value, attributes, point.time_unix_nano)
            })
            .collect();
        points.sort_by(|a, b| a.0.cmp(&b.0));
        // The four measures that were executed; the one that was not has no point.
        let names: Vec<(&str, f64)> = points.iter().map(|(name, value, ..)| (name.as_str(), *value)).collect();
        assert_eq!(names, [("Login", 10_001.0), ("main", 10_004.0), ("open_login", 10_000.0), ("say \"hi\", to\\all\nnow", 1.5)]);
        let common = |item: &str, measure: &str, status: &str| {
            vec![format!("item_ref={item}"), "location=rome".to_owned(), format!("measure={measure}"), format!("status={status}"), "tenant=our tenant".to_owned(), "testcase=portal login".to_owned(), format!("testcase_id={TESTCASE_ID}")]
        };
        assert_eq!(points[2].2, common("main/node/n2", "open_login", "timed_out"));
        let mut looped = common("main/node/n4/detail/a,b=c", "say \"hi\", to\\all\nnow", "warning");
        looped.insert(1, "iteration=2/b".to_owned());
        assert_eq!(points[3].2, looped);
        // The time of a point is the start of its measure, not the moment of the sending.
        let at = |us: i64| u64::try_from((stored.run.started_at + TimeDelta::microseconds(us)).timestamp_nanos_opt().unwrap()).unwrap();
        assert_eq!((points[1].3, points[2].3), (at(310_000), at(312_000)));
    }

    #[test]
    fn a_tenant_name_is_one_segment_of_the_path_of_the_run() {
        let mut stored = fixed_run();
        stored.tenant = "a/b c".to_owned();
        assert_eq!(stored.api_path(), format!("/alpha/v1/a%2Fb%20c/runs/{RUN_ID}"));
    }
}
