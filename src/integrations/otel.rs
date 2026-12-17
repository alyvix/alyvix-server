// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Export of the measures as OpenTelemetry traces and metrics (OTLP over HTTP).
//!
//! Each channel has its own tracer provider (the global one is never touched) with a batch span
//! processor: spans are recorded without I/O and exported by the processor's own thread, which
//! is why the exporter uses the blocking HTTP client. The runs of the new test cases also send
//! gauges, as OTLP requests that are made here, so that each point keeps the time of its measure.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use opentelemetry::trace::{
    Span, SpanKind, Status, TraceContextExt, Tracer, TracerProvider as _,
};
use opentelemetry::{Context, KeyValue, Value as OtelValue};
use opentelemetry_otlp::{Protocol, SpanExporter, WithExportConfig, WithHttpConfig};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue as OtlpKeyValue, any_value};
use opentelemetry_proto::tonic::metrics::v1::{Metric, ResourceMetrics, ScopeMetrics};
use opentelemetry_proto::tonic::resource::v1::Resource as OtlpResource;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{
    Sampler, SdkTracerProvider, SpanData, SpanExporter as SdkSpanExporter,
};
use prost::Message as _;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::pyjson::py_str;
use crate::secrets::SecretString;
use crate::version::SERVER_VERSION;

/// The longest wait for one request to the collector of a channel, with spans or with gauges.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A channel with its credentials, decrypted from the secrets store into memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtelChannel {
    pub id: i32,
    pub service_name: String,
    pub deployment_environment: String,
    pub endpoint: String,
    pub authorization_header: SecretString,
    pub tenant_secret: SecretString,
    pub ca_certificate: SecretString,
}

/// The CA file of a channel in the previous versions; read only by the upgrade.
pub fn channel_cert_file(cert_dir: &Path, channel_id: i32) -> PathBuf {
    channel_dir(cert_dir, channel_id).join(format!("ca_channel_{channel_id}.crt"))
}

pub fn channel_dir(cert_dir: &Path, channel_id: i32) -> PathBuf {
    cert_dir.join(format!("channel_{channel_id}"))
}

fn time_from_ns(ns: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(u64::try_from(ns).unwrap_or(0))
}

/// `start + milliseconds * 10**6`, with the milliseconds as sent by the agent.
fn end_ns(start_ns: i64, milliseconds: &Value) -> Result<i64> {
    if let Some(int) = milliseconds.as_i64() {
        return Ok(start_ns.saturating_add(int.saturating_mul(1_000_000)));
    }
    milliseconds
        .as_f64()
        .map(|float| start_ns.saturating_add((float * 1e6) as i64))
        .ok_or_else(|| anyhow!("the duration is not a number"))
}

fn required<'a>(perf: &'a Map<String, Value>, key: &str) -> Result<&'a Value> {
    perf.get(key).ok_or_else(|| anyhow!("missing {key}"))
}

fn attribute(key: &'static str, value: &Value) -> Option<KeyValue> {
    let value = match value {
        Value::Null => return None,
        Value::Bool(flag) => OtelValue::Bool(*flag),
        Value::Number(number) => match number.as_i64() {
            Some(int) => OtelValue::I64(int),
            None => OtelValue::F64(number.as_f64()?),
        },
        Value::String(text) => OtelValue::from(text.clone()),
        _ => return None,
    };
    Some(KeyValue::new(key, value))
}

fn username(perf: &Map<String, Value>) -> Result<KeyValue> {
    Ok(KeyValue::new(
        "username",
        format!(
            "{}\\{}",
            py_str(required(perf, "domain")?),
            py_str(required(perf, "username")?)
        ),
    ))
}

/// A parent span for the test case and a child span per executed transaction.
fn record_spans<T: Tracer>(
    tracer: &T,
    performances: &[Map<String, Value>],
    test_case_start_ns: i64,
) -> Result<()>
where
    T::Span: Send + Sync + 'static,
{
    let first = performances.first().context("no measures")?;
    let test_case_exit = required(first, "test_case_exit")?;
    let parent_end = end_ns(test_case_start_ns, required(first, "test_case_duration_ms")?)?;
    let mut attributes = vec![username(first)?];
    attributes.extend(attribute(
        "test_case_execution_code",
        required(first, "test_case_execution_code")?,
    ));
    attributes.extend(attribute("test_case_exit", test_case_exit));
    let mut parent = tracer
        .span_builder(py_str(required(first, "test_case_name")?))
        .with_kind(SpanKind::Server)
        .with_start_time(time_from_ns(test_case_start_ns))
        .with_attributes(attributes)
        .start(tracer);
    if test_case_exit.as_str() == Some("false") {
        parent.set_status(Status::error(""));
    }
    let context = Context::new().with_span(parent);

    for perf in performances {
        let Some(duration_ms) = perf
            .get("transaction_performance_ms")
            .filter(|value| !value.is_null())
        else {
            continue;
        };
        let start_ns = required(perf, "timestamp_epoch")?
            .as_i64()
            .context("timestamp_epoch is not an integer")?;
        let transaction_exit = required(perf, "transaction_exit")?;
        let mut attributes = vec![username(perf)?];
        attributes.extend(attribute(
            "test_case_execution_code",
            required(perf, "test_case_execution_code")?,
        ));
        attributes.extend(attribute("transaction_exit", transaction_exit));
        for key in [
            "transaction_timeout_ms",
            "transaction_warning_ms",
            "transaction_critical_ms",
        ] {
            if let Some(value) = perf.get(key) {
                attributes.extend(attribute(key, value));
            }
        }
        let mut span = tracer
            .span_builder(py_str(required(perf, "transaction_name")?))
            .with_kind(SpanKind::Server)
            .with_start_time(time_from_ns(start_ns))
            .with_attributes(attributes)
            .start_with_context(tracer, &context);
        if transaction_exit.as_str() == Some("fail") {
            span.set_status(Status::error(""));
        }
        span.end_with_timestamp(time_from_ns(end_ns(start_ns, duration_ms)?));
    }

    context
        .span()
        .end_with_timestamp(time_from_ns(parent_end));
    Ok(())
}

fn hostname() -> String {
    crate::platform::hostname().unwrap_or_default()
}

/// Logs the failed exports (timeouts, refused connections, HTTP errors): the batch processor
/// runs them on its own thread and would otherwise drop the spans without telling anyone.
#[derive(Debug)]
struct LoggingExporter {
    inner: SpanExporter,
    channel_id: i32,
}

impl SdkSpanExporter for LoggingExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let spans = batch.len();
        let result = self.inner.export(batch).await;
        if let Err(err) = &result {
            tracing::error!(
                "Unable to send {spans} spans on OTEL channel {}: {err}",
                self.channel_id
            );
        }
        result
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

/// The CA that the collector of the channel is checked against.
fn ca_certificate(channel: &OtelChannel) -> Result<reqwest::Certificate> {
    reqwest::Certificate::from_pem(channel.ca_certificate.expose().as_bytes())
        .with_context(|| format!("invalid CA certificate of OTEL channel {}", channel.id))
}

/// The OTLP path of a signal on the collector of the channel: traces and metrics go to the same one.
/// The previous versions took an endpoint without TLS, so it is still taken: the log says
/// what that means, each time the client of the channel is made.
fn warn_when_in_clear(channel: &OtelChannel) {
    if !channel.endpoint.to_ascii_lowercase().starts_with("https://") {
        tracing::warn!(
            class_name = "Otel",
            "The OpenTelemetry channel {} sends its authorization header and its tenant secret in clear: \
             its endpoint does not start with https://",
            channel.id
        );
    }
}

fn endpoint(channel: &OtelChannel, signal: &str) -> String {
    format!("{}/v1/{signal}", channel.endpoint.trim_end_matches('/'))
}

fn headers(channel: &OtelChannel) -> HashMap<String, String> {
    HashMap::from([(
        "Authorization".to_owned(),
        channel.authorization_header.expose().to_owned(),
    )])
}

/// What every span and every gauge of a channel says about its sender.
fn resource_attributes(channel: &OtelChannel) -> [(&'static str, String); 5] {
    [
        ("service.name", channel.service_name.clone()),
        ("service.version", SERVER_VERSION.to_owned()),
        ("host.name", hostname()),
        ("deployment.environment", channel.deployment_environment.clone()),
        ("tenant_secret", channel.tenant_secret.expose().to_owned()),
    ]
}

fn resource(channel: &OtelChannel) -> Resource {
    Resource::builder().with_attributes(resource_attributes(channel).map(|(key, value)| KeyValue::new(key, value))).build()
}

/// An attribute with a text value, as an OTLP request writes it.
pub fn text_attribute(key: &str, value: String) -> OtlpKeyValue {
    OtlpKeyValue { key: key.to_owned(), value: Some(AnyValue { value: Some(any_value::Value::StringValue(value)) }), ..Default::default() }
}

/// Blocking: builds the HTTP client.
fn create_provider(channel: &OtelChannel) -> Result<SdkTracerProvider> {
    let exporter = SpanExporter::builder()
        .with_http()
        // The deadline of the exporter does not stop a request that is under way: the client does.
        .with_http_client(reqwest::blocking::Client::builder().add_root_certificate(ca_certificate(channel)?).redirect(reqwest::redirect::Policy::none()).timeout(REQUEST_TIMEOUT).build()?)
        .with_protocol(Protocol::HttpBinary)
        .with_endpoint(endpoint(channel, "traces"))
        .with_headers(headers(channel))
        .with_timeout(REQUEST_TIMEOUT)
        .build()?;
    Ok(SdkTracerProvider::builder()
        .with_resource(resource(channel))
        .with_sampler(Sampler::AlwaysOn)
        .with_batch_exporter(LoggingExporter {
            inner: exporter,
            channel_id: channel.id,
        })
        .build())
}

/// Blocking: builds the HTTP client that sends the gauges of a channel.
fn create_metrics_client(channel: &OtelChannel) -> Result<reqwest::Client> {
    // The measures and their headers go to the address of the channel, and nowhere it points to.
    Ok(reqwest::Client::builder().add_root_certificate(ca_certificate(channel)?).redirect(reqwest::redirect::Policy::none()).timeout(REQUEST_TIMEOUT).build()?)
}

/// Flushes and stops a provider off the async threads.
async fn shutdown(stop: impl FnOnce() -> OTelSdkResult + Send + 'static) {
    let result = tokio::task::spawn_blocking(stop).await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::debug!("Error while stopping an OTEL provider: {err}"),
        Err(err) => tracing::debug!("OTEL provider shutdown failed: {err}"),
    }
}

#[derive(Default)]
pub struct OtelExporter {
    providers: Mutex<HashMap<i32, (OtelChannel, SdkTracerProvider)>>,
    metrics_clients: Mutex<HashMap<i32, (OtelChannel, reqwest::Client)>>,
}

impl OtelExporter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The HTTP client for the gauges of a channel, made again when the channel changed.
    async fn metrics_client(&self, channel: &OtelChannel) -> Result<reqwest::Client> {
        let mut clients = self.metrics_clients.lock().await;
        if let Some((cached, client)) = clients.get(&channel.id)
            && cached == channel
        {
            return Ok(client.clone());
        }
        warn_when_in_clear(channel);
        let owned = channel.clone();
        let client = tokio::task::spawn_blocking(move || create_metrics_client(&owned)).await??;
        clients.insert(channel.id, (channel.clone(), client.clone()));
        Ok(client)
    }

    /// Sends one metric to the collector of a channel and waits for the answer. The request is
    /// made here and not by a meter of the SDK, which gives every point the time of the sending:
    /// the points arrive with the times that they carry.
    pub async fn send_metric(&self, channel: &OtelChannel, scope: &str, metric: Metric) -> Result<()> {
        let client = self.metrics_client(channel).await?;
        let resource = OtlpResource { attributes: resource_attributes(channel).into_iter().map(|(key, value)| text_attribute(key, value)).collect(), ..Default::default() };
        let scope_metrics = ScopeMetrics { scope: Some(InstrumentationScope { name: scope.to_owned(), ..Default::default() }), metrics: vec![metric], ..Default::default() };
        let request = ExportMetricsServiceRequest { resource_metrics: vec![ResourceMetrics { resource: Some(resource), scope_metrics: vec![scope_metrics], ..Default::default() }] };
        let response = client
            .post(endpoint(channel, "metrics"))
            .header(CONTENT_TYPE, "application/x-protobuf")
            .header(AUTHORIZATION, channel.authorization_header.expose())
            .body(request.encode_to_vec())
            .send()
            .await
            .map_err(|err| anyhow!("the gauges were not sent: {}", err.without_url()))?;
        if !response.status().is_success() {
            bail!("the collector answered {} to the gauges", response.status());
        }
        Ok(())
    }

    pub async fn provider(&self, channel: &OtelChannel) -> Result<SdkTracerProvider> {
        let mut providers = self.providers.lock().await;
        if let Some((cached, provider)) = providers.get(&channel.id)
            && cached == channel
        {
            return Ok(provider.clone());
        }
        if let Some((_, old)) = providers.remove(&channel.id) {
            shutdown(move || old.shutdown()).await;
        }
        warn_when_in_clear(channel);
        let owned = channel.clone();
        let provider = tokio::task::spawn_blocking(move || create_provider(&owned)).await??;
        providers.insert(channel.id, (channel.clone(), provider.clone()));
        Ok(provider)
    }

    pub async fn export(
        &self,
        channel: &OtelChannel,
        performances: &[Map<String, Value>],
        test_case_start_ns: i64,
    ) {
        if performances.is_empty() {
            return;
        }
        let result = match self.provider(channel).await {
            Ok(provider) => {
                let tracer = provider.tracer(channel.service_name.clone());
                record_spans(&tracer, performances, test_case_start_ns)
            }
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            tracing::error!(
                "Unable to export the measures on OTEL channel {}: {err:#}",
                channel.id
            );
        }
    }

    pub async fn invalidate(&self, channel_id: i32) {
        let removed = self.providers.lock().await.remove(&channel_id);
        if let Some((_, provider)) = removed {
            shutdown(move || provider.shutdown()).await;
        }
        self.metrics_clients.lock().await.remove(&channel_id);
    }

    pub async fn close_all(&self) {
        let providers: Vec<SdkTracerProvider> = self
            .providers
            .lock()
            .await
            .drain()
            .map(|(_, (_, provider))| provider)
            .collect();
        for provider in providers {
            shutdown(move || provider.shutdown()).await;
        }
        self.metrics_clients.lock().await.clear();
    }
}
