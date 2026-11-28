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
use opentelemetry_sdk::logs::BatchLogProcessor;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::trace::BatchSpanProcessor;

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
pub fn add_exporters(
    builder: logfire::config::LogfireConfigBuilder,
) -> logfire::config::LogfireConfigBuilder {
    if !enabled() {
        return builder;
    }
    let endpoint =
        env::var("OTEL_EXPORTER_OTLP_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.into());
    let endpoint = endpoint.trim_end_matches('/');
    let headers = parse_headers(&env::var("OTEL_EXPORTER_OTLP_HEADERS").unwrap_or_default());
    let spans = span_exporter(endpoint, Some(headers.clone())).expect("neon span exporter");
    let logs = log_exporter(endpoint, Some(headers.clone())).expect("neon log exporter");
    let metrics = metric_exporter(endpoint, Some(headers)).expect("neon metric exporter");
    builder
        .with_additional_span_processor(BatchSpanProcessor::builder(spans).build())
        .with_advanced_options(
            AdvancedOptions::default().with_log_processor(BatchLogProcessor::builder(logs).build()),
        )
        .with_metrics(Some(
            MetricsOptions::default()
                .with_additional_reader(PeriodicReader::builder(metrics).build()),
        ))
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
