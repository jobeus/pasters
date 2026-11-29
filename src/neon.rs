//! Traces, logs and metrics to neon (jobe's self-hosted OTLP backend), beside Logfire.
//!
//! On grizzly deployd sets the standard `OTEL_*` variables for every release
//! (`OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_RESOURCE_ATTRIBUTES` with `service.version` = the
//! commit) and the app's `.env` holds its neon write token as
//! `OTEL_EXPORTER_OTLP_HEADERS=Authorization=nnw_…`. With no headers set, nothing is added
//! and nothing is sent. The Logfire SDK keeps doing the instrumenting; this only adds
//! neon's exporters to it (the `logfire` crate itself ignores `OTEL_EXPORTER_OTLP_ENDPOINT`).

use std::collections::HashMap;
use std::env;

use logfire::config::{AdvancedOptions, MetricsOptions};
use logfire::exporters::{log_exporter, metric_exporter, span_exporter};
use opentelemetry::Context;
use opentelemetry_sdk::logs::log_processor_with_async_runtime::BatchLogProcessor;
use opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader;
use opentelemetry_sdk::runtime;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:4318";

/// `k=v,k2=v2` (the OTLP headers format; values may be percent-encoded).
fn parse_headers(raw: &str) -> HashMap<String, String> {
    raw.split(',')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), percent_decode(v.trim())))
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `service.version` from `OTEL_RESOURCE_ATTRIBUTES` (deployd: the release's commit), if set.
pub fn version_from_env() -> Option<String> {
    env::var("OTEL_RESOURCE_ATTRIBUTES").ok().and_then(|attrs| {
        attrs
            .split(',')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| k.trim() == "service.version")
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

/// Whether neon is configured (a token in `OTEL_EXPORTER_OTLP_HEADERS`).
pub fn enabled() -> bool {
    env::var("OTEL_EXPORTER_OTLP_HEADERS").is_ok_and(|h| !h.trim().is_empty())
        && env::var("OTEL_SDK_DISABLED").map_or(true, |v| v != "true")
}

/// Add neon's span, log and metric exporters to a Logfire configuration (no-op without a token).
///
/// The OTLP/HTTP exporters need a Tokio reactor, and the SDK's plain batch processors run on
/// threads of their own that have none (they panic: "there is no reactor running"). So, as
/// the logfire crate does for its own exporters, they run on a small current-thread runtime
/// in a background thread, with telemetry suppressed there so exporting isn't traced.
pub fn add_exporters(
    builder: logfire::config::LogfireConfigBuilder,
) -> logfire::config::LogfireConfigBuilder {
    if !enabled() {
        return builder;
    }
    let endpoint =
        env::var("OTEL_EXPORTER_OTLP_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.into());
    let endpoint = endpoint.trim_end_matches('/').to_string();
    let headers = parse_headers(&env::var("OTEL_EXPORTER_OTLP_HEADERS").unwrap_or_default());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name("neon-export")
        .build()
        .expect("neon export runtime");
    let handle = rt.handle().clone();
    std::thread::Builder::new()
        .name("neon-export".into())
        .spawn(move || {
            let _quiet = Context::enter_telemetry_suppressed_scope();
            rt.block_on(std::future::pending::<()>());
        })
        .expect("neon export thread");

    // The processors spawn their tasks on the runtime when built; build them from a thread
    // that has it entered (and isn't inside the app's own runtime).
    let (spans, logs, metrics) = std::thread::scope(|s| {
        s.spawn(|| {
            let _quiet = Context::enter_telemetry_suppressed_scope();
            let _rt = handle.enter();
            let spans =
                span_exporter(&endpoint, Some(headers.clone())).expect("neon span exporter");
            let logs = log_exporter(&endpoint, Some(headers.clone())).expect("neon log exporter");
            let metrics = metric_exporter(&endpoint, Some(headers)).expect("neon metric exporter");
            (
                BatchSpanProcessor::builder(spans, runtime::Tokio).build(),
                BatchLogProcessor::builder(logs, runtime::Tokio).build(),
                PeriodicReader::builder(metrics, runtime::Tokio).build(),
            )
        })
        .join()
        .expect("building neon's processors")
    });
    builder
        .with_additional_span_processor(spans)
        .with_advanced_options(AdvancedOptions::default().with_log_processor(logs))
        .with_metrics(Some(
            MetricsOptions::default().with_additional_reader(metrics),
        ))
}

/// `http.server.request.duration` (seconds), the OTel HTTP server metric, through the global
/// meter, Logfire's provider (which neon's reader is attached to). `route` is the route template (`/{name}`), never
/// the raw path, so paste ids and the like don't each become a series.
pub fn record_request(method: &str, route: &str, status: u16, seconds: f64) {
    use std::sync::LazyLock;
    static DURATION: LazyLock<opentelemetry::metrics::Histogram<f64>> = LazyLock::new(|| {
        // the global meter: Logfire's provider once configured, a no-op before (tests)
        opentelemetry::global::meter("http")
            .f64_histogram("http.server.request.duration")
            .with_unit("s")
            .with_description("Duration of HTTP server requests.")
            .build()
    });
    DURATION.record(
        seconds,
        &[
            opentelemetry::KeyValue::new("http.request.method", method.to_string()),
            opentelemetry::KeyValue::new("http.route", route.to_string()),
            opentelemetry::KeyValue::new("http.response.status_code", i64::from(status)),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers() {
        let h = parse_headers("Authorization=nnw_abc, X-Neon-Project=a%2Fb,bad,=x");
        assert_eq!(h.get("Authorization").map(String::as_str), Some("nnw_abc"));
        assert_eq!(h.get("X-Neon-Project").map(String::as_str), Some("a/b"));
        assert_eq!(h.len(), 2);
    }

    #[test]
    fn decode_edge() {
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(percent_decode("%41"), "A");
    }
}
