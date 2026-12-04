use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const LATENCY_BUCKETS: [f64; 10] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0];

#[derive(Default)]
struct HistogramData {
    buckets: [u64; 10],
    count: u64,
    sum: f64,
}

impl HistogramData {
    fn observe(&mut self, value: f64) {
        self.count += 1;
        self.sum += value;
        for (idx, bound) in LATENCY_BUCKETS.iter().enumerate() {
            if value <= *bound {
                self.buckets[idx] += 1;
            }
        }
    }
}

/// Thread-safe Prometheus metrics registry for HTTP, MCP tool calls, and Amazon API calls.
#[derive(Default)]
pub struct MetricsRegistry {
    http_requests: Mutex<BTreeMap<(String, String, String), u64>>,
    http_duration: Mutex<HistogramData>,
    tool_calls: Mutex<BTreeMap<(String, String), u64>>,
    tool_duration: Mutex<BTreeMap<String, HistogramData>>,
    amazon_requests: Mutex<BTreeMap<String, u64>>,
    session_ready: AtomicU64,
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_http_request(&self, method: &str, route: &str, status: u16, duration_secs: f64) {
        let status_class = match status {
            200..=299 => "2xx",
            300..=399 => "3xx",
            400..=499 => "4xx",
            500..=599 => "5xx",
            _ => "other",
        };
        if let Ok(mut map) = self.http_requests.lock() {
            let key = (
                method.to_string(),
                route.to_string(),
                status_class.to_string(),
            );
            *map.entry(key).or_insert(0) += 1;
        }
        if let Ok(mut hist) = self.http_duration.lock() {
            hist.observe(duration_secs);
        }
    }

    pub fn record_tool_call(&self, tool: &str, success: bool, duration_secs: f64) {
        let outcome = if success { "success" } else { "error" };
        if let Ok(mut map) = self.tool_calls.lock() {
            let key = (tool.to_string(), outcome.to_string());
            *map.entry(key).or_insert(0) += 1;
        }
        if let Ok(mut map) = self.tool_duration.lock() {
            map.entry(tool.to_string())
                .or_default()
                .observe(duration_secs);
        }
    }

    pub fn record_amazon_request(&self, outcome: &str) {
        if let Ok(mut map) = self.amazon_requests.lock() {
            *map.entry(outcome.to_string()).or_insert(0) += 1;
        }
    }

    pub fn set_session_ready(&self, ready: bool) {
        self.session_ready
            .store(u64::from(ready), Ordering::Relaxed);
    }

    pub fn render_prometheus(&self) -> String {
        let mut out = String::new();

        out.push_str("# HELP alexa_mcp_http_requests_total Total HTTP requests handled.\n");
        out.push_str("# TYPE alexa_mcp_http_requests_total counter\n");
        if let Ok(map) = self.http_requests.lock() {
            for ((method, route, status_class), count) in map.iter() {
                let _ = writeln!(
                    out,
                    "alexa_mcp_http_requests_total{{method=\"{}\",route=\"{}\",status_class=\"{}\"}} {}",
                    escape_label(method),
                    escape_label(route),
                    escape_label(status_class),
                    count
                );
            }
        }

        out.push_str("# HELP alexa_mcp_http_request_duration_seconds HTTP request latency.\n");
        out.push_str("# TYPE alexa_mcp_http_request_duration_seconds histogram\n");
        if let Ok(hist) = self.http_duration.lock() {
            for (idx, bound) in LATENCY_BUCKETS.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "alexa_mcp_http_request_duration_seconds_bucket{{le=\"{bound}\"}} {}",
                    hist.buckets[idx]
                );
            }
            let _ = writeln!(
                out,
                "alexa_mcp_http_request_duration_seconds_bucket{{le=\"+Inf\"}} {}",
                hist.count
            );
            let _ = writeln!(
                out,
                "alexa_mcp_http_request_duration_seconds_sum {:.6}",
                hist.sum
            );
            let _ = writeln!(
                out,
                "alexa_mcp_http_request_duration_seconds_count {}",
                hist.count
            );
        }

        out.push_str("# HELP alexa_mcp_tool_calls_total Total MCP tools/call invocations.\n");
        out.push_str("# TYPE alexa_mcp_tool_calls_total counter\n");
        if let Ok(map) = self.tool_calls.lock() {
            for ((tool, outcome), count) in map.iter() {
                let _ = writeln!(
                    out,
                    "alexa_mcp_tool_calls_total{{tool=\"{}\",outcome=\"{}\"}} {}",
                    escape_label(tool),
                    escape_label(outcome),
                    count
                );
            }
        }

        out.push_str("# HELP alexa_mcp_tool_call_duration_seconds MCP tool call latency.\n");
        out.push_str("# TYPE alexa_mcp_tool_call_duration_seconds histogram\n");
        if let Ok(map) = self.tool_duration.lock() {
            for (tool, hist) in map.iter() {
                let escaped = escape_label(tool);
                for (idx, bound) in LATENCY_BUCKETS.iter().enumerate() {
                    let _ = writeln!(
                        out,
                        "alexa_mcp_tool_call_duration_seconds_bucket{{tool=\"{escaped}\",le=\"{bound}\"}} {}",
                        hist.buckets[idx]
                    );
                }
                let _ = writeln!(
                    out,
                    "alexa_mcp_tool_call_duration_seconds_bucket{{tool=\"{escaped}\",le=\"+Inf\"}} {}",
                    hist.count
                );
                let _ = writeln!(
                    out,
                    "alexa_mcp_tool_call_duration_seconds_sum{{tool=\"{escaped}\"}} {:.6}",
                    hist.sum
                );
                let _ = writeln!(
                    out,
                    "alexa_mcp_tool_call_duration_seconds_count{{tool=\"{escaped}\"}} {}",
                    hist.count
                );
            }
        }

        out.push_str(
            "# HELP alexa_mcp_amazon_requests_total Total outbound Amazon API requests.\n",
        );
        out.push_str("# TYPE alexa_mcp_amazon_requests_total counter\n");
        if let Ok(map) = self.amazon_requests.lock() {
            for (outcome, count) in map.iter() {
                let _ = writeln!(
                    out,
                    "alexa_mcp_amazon_requests_total{{outcome=\"{}\"}} {}",
                    escape_label(outcome),
                    count
                );
            }
        }

        out.push_str("# HELP alexa_mcp_session_ready Whether the Amazon session is currently valid (1=ready, 0=not ready).\n");
        out.push_str("# TYPE alexa_mcp_session_ready gauge\n");
        let _ = writeln!(
            out,
            "alexa_mcp_session_ready {}",
            self.session_ready.load(Ordering::Relaxed)
        );

        out
    }
}

fn escape_label(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_prometheus_counters_histograms_and_gauge() {
        let metrics = MetricsRegistry::new();
        metrics.record_http_request("GET", "/health", 200, 0.012);
        metrics.record_tool_call("alexa_announce", true, 0.045);
        metrics.record_amazon_request("success");
        metrics.set_session_ready(true);

        let body = metrics.render_prometheus();
        assert!(body.contains(
            "alexa_mcp_http_requests_total{method=\"GET\",route=\"/health\",status_class=\"2xx\"} 1"
        ));
        assert!(body
            .contains("alexa_mcp_tool_calls_total{tool=\"alexa_announce\",outcome=\"success\"} 1"));
        assert!(body.contains("alexa_mcp_amazon_requests_total{outcome=\"success\"} 1"));
        assert!(body.contains("alexa_mcp_session_ready 1"));
        assert!(body.contains("alexa_mcp_http_request_duration_seconds_count 1"));
    }
}
