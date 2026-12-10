// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Export of the measures as OpenTelemetry traces and metrics (OTLP over HTTP).
//!
//! Each channel has its own tracer provider (the global one is never touched) with a batch span
//! processor: spans are recorded without I/O and exported by the processor's own thread, which
//! is why the exporter uses the blocking HTTP client. The runs of the new test cases also send
//! gauges, through a meter provider of the channel that is made the first time it is needed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use opentelemetry::trace::{
    Span, SpanKind, Status, TraceContextExt, Tracer, TracerProvider as _,
};
use opentelemetry::{Context, KeyValue, Value as OtelValue};
use opentelemetry_otlp::{MetricExporter, Protocol, SpanExporter, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::{SdkMeterProvider, Temporality};
use opentelemetry_sdk::trace::{
    Sampler, SdkTracerProvider, SpanData, SpanExporter as SdkSpanExporter,
};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::pyjson::py_str;
use crate::secrets::SecretString;
use crate::version::SERVER_VERSION;

/// The longest wait for one request that sends gauges to the collector of a channel.
const METRICS_TIMEOUT: Duration = Duration::from_secs(10);
/// What a flush of the gauges may take on top of its request.
const FLUSH_MARGIN: Duration = Duration::from_secs(2);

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

/// An HTTP client that trusts the CA of the channel.
fn client(channel: &OtelChannel) -> Result<reqwest::blocking::ClientBuilder> {
    let certificate = reqwest::Certificate::from_pem(channel.ca_certificate.expose().as_bytes())
        .with_context(|| format!("invalid CA certificate of OTEL channel {}", channel.id))?;
    Ok(reqwest::blocking::Client::builder().add_root_certificate(certificate))
}

/// The OTLP path of a signal on the collector of the channel: traces and metrics go to the same one.
fn endpoint(channel: &OtelChannel, signal: &str) -> String {
    format!("{}/v1/{signal}", channel.endpoint.trim_end_matches('/'))
}

fn headers(channel: &OtelChannel) -> HashMap<String, String> {
    HashMap::from([(
        "Authorization".to_owned(),
        channel.authorization_header.expose().to_owned(),
    )])
}

fn resource(channel: &OtelChannel) -> Resource {
    Resource::builder()
        .with_attributes([
            KeyValue::new("service.name", channel.service_name.clone()),
            KeyValue::new("service.version", SERVER_VERSION),
            KeyValue::new("host.name", hostname()),
            KeyValue::new("deployment.environment", channel.deployment_environment.clone()),
            KeyValue::new("tenant_secret", channel.tenant_secret.expose().to_owned()),
        ])
        .build()
}

/// Blocking: builds the HTTP client.
fn create_provider(channel: &OtelChannel) -> Result<SdkTracerProvider> {
    let exporter = SpanExporter::builder()
        .with_http()
        .with_http_client(client(channel)?.build()?)
        .with_protocol(Protocol::HttpBinary)
        .with_endpoint(endpoint(channel, "traces"))
        .with_headers(headers(channel))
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

/// Blocking: builds the HTTP client. The periodic reader of the provider has a thread of its own.
fn create_meter_provider(channel: &OtelChannel) -> Result<SdkMeterProvider> {
    // The deadline of the exporter does not stop a request that is under way: the client does.
    let client = client(channel)?.timeout(METRICS_TIMEOUT).build()?;
    let exporter = MetricExporter::builder()
        .with_http()
        .with_http_client(client)
        .with_protocol(Protocol::HttpBinary)
        .with_endpoint(endpoint(channel, "metrics"))
        .with_headers(headers(channel))
        .with_timeout(METRICS_TIMEOUT)
        // Each value is sent once: a gauge that nothing records again is not sent again.
        .with_temporality(Temporality::Delta)
        .build()?;
    Ok(SdkMeterProvider::builder()
        .with_resource(resource(channel))
        .with_periodic_exporter(exporter)
        .build())
}

/// Sends at once what the gauges of a provider recorded, off the async threads. The request has
/// its own timeout, and the wait is bounded too.
pub async fn flush_metrics(provider: SdkMeterProvider) -> Result<()> {
    let flushed = tokio::task::spawn_blocking(move || provider.force_flush());
    match tokio::time::timeout(METRICS_TIMEOUT + FLUSH_MARGIN, flushed).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(err))) => bail!("the gauges were not sent: {err}"),
        Ok(Err(err)) => bail!("the gauges were not sent: {err}"),
        Err(_) => bail!("the collector did not answer within {} seconds", METRICS_TIMEOUT.as_secs()),
    }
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
    meter_providers: Mutex<HashMap<i32, (OtelChannel, SdkMeterProvider)>>,
}

impl OtelExporter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The meter provider of a channel, made again when the channel changed.
    pub async fn meter_provider(&self, channel: &OtelChannel) -> Result<SdkMeterProvider> {
        let mut providers = self.meter_providers.lock().await;
        if let Some((cached, provider)) = providers.get(&channel.id)
            && cached == channel
        {
            return Ok(provider.clone());
        }
        if let Some((_, old)) = providers.remove(&channel.id) {
            shutdown(move || old.shutdown()).await;
        }
        let owned = channel.clone();
        let provider = tokio::task::spawn_blocking(move || create_meter_provider(&owned)).await??;
        providers.insert(channel.id, (channel.clone(), provider.clone()));
        Ok(provider)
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
        let removed = self.meter_providers.lock().await.remove(&channel_id);
        if let Some((_, provider)) = removed {
            shutdown(move || provider.shutdown()).await;
        }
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
        let meter_providers: Vec<SdkMeterProvider> = self.meter_providers.lock().await.drain().map(|(_, (_, provider))| provider).collect();
        for provider in meter_providers {
            shutdown(move || provider.shutdown()).await;
        }
    }
}
