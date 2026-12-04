use reqwest::Client;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};

static SPAN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Non-sensitive audit record for an MCP `tools/call` invocation.
#[derive(Debug, Clone)]
pub struct ToolCallAudit {
    pub tool_name: String,
    pub outcome: &'static str,
    pub duration_ms: u64,
    pub start_time_ns: u128,
    pub end_time_ns: u128,
    pub protocol_version: String,
    pub request_id: String,
    pub error_kind: Option<String>,
}

/// Asynchronous OTLP/HTTP JSON trace exporter for OpenObserve auditability.
#[derive(Clone)]
pub struct OtlpAuditor {
    traces_url: Option<String>,
    headers: Vec<(String, String)>,
    service_name: String,
    http: Client,
}

impl OtlpAuditor {
    pub fn new(
        endpoint: Option<String>,
        headers: Vec<(String, String)>,
        service_name: String,
    ) -> Self {
        let traces_url = endpoint.map(|raw| normalize_traces_url(&raw));
        let http = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("failed to build OTLP HTTP client");
        Self {
            traces_url,
            headers,
            service_name,
            http,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.traces_url.is_some()
    }

    /// Emits an OTLP span for the tool call without blocking the caller.
    pub fn emit_tool_call_audit(&self, audit: ToolCallAudit) {
        let Some(url) = self.traces_url.clone() else {
            return;
        };
        let payload = build_otlp_payload(&self.service_name, &audit);
        let http = self.http.clone();
        let headers = self.headers.clone();

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut req = http
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .json(&payload);
                for (name, value) in headers {
                    req = req.header(name, value);
                }
                match req.send().await {
                    Ok(resp) if resp.status().is_success() => {
                        debug!(
                            event = "otlp_audit_exported",
                            tool = %audit.tool_name,
                            status = resp.status().as_u16()
                        );
                    }
                    Ok(resp) => {
                        warn!(
                            event = "otlp_audit_rejected",
                            tool = %audit.tool_name,
                            status = resp.status().as_u16()
                        );
                    }
                    Err(err) => {
                        warn!(
                            event = "otlp_audit_failed",
                            tool = %audit.tool_name,
                            error = %err
                        );
                    }
                }
            });
        }
    }
}

pub fn now_unix_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn normalize_traces_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/traces") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1/traces")
    }
}

pub fn build_otlp_payload(service_name: &str, audit: &ToolCallAudit) -> Value {
    let seq = SPAN_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let trace_id = format!("{:016x}{:016x}", audit.start_time_ns as u64, seq ^ pid);
    let span_id = format!("{:016x}", seq.wrapping_mul(0x9e37_79b9_7f4a_7c15));

    let mut attributes = vec![
        json!({ "key": "mcp.tool.name", "value": { "stringValue": audit.tool_name } }),
        json!({ "key": "mcp.tool.outcome", "value": { "stringValue": audit.outcome } }),
        json!({ "key": "mcp.tool.duration_ms", "value": { "intValue": audit.duration_ms.to_string() } }),
        json!({ "key": "mcp.protocol.version", "value": { "stringValue": audit.protocol_version } }),
        json!({ "key": "http.request_id", "value": { "stringValue": audit.request_id } }),
    ];
    if let Some(err_kind) = &audit.error_kind {
        attributes.push(json!({
            "key": "error.type",
            "value": { "stringValue": err_kind }
        }));
    }

    let status_code = if audit.outcome == "success" { 1 } else { 2 };

    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    { "key": "service.name", "value": { "stringValue": service_name } },
                    { "key": "service.version", "value": { "stringValue": env!("CARGO_PKG_VERSION") } }
                ]
            },
            "scopeSpans": [{
                "scope": {
                    "name": "alexa-mcp.audit",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "spans": [{
                    "traceId": trace_id,
                    "spanId": span_id,
                    "name": format!("mcp.tools.call/{}", audit.tool_name),
                    "kind": 2,
                    "startTimeUnixNano": audit.start_time_ns.to_string(),
                    "endTimeUnixNano": audit.end_time_ns.to_string(),
                    "attributes": attributes,
                    "status": { "code": status_code }
                }]
            }]
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn normalizes_otlp_traces_url() {
        assert_eq!(
            normalize_traces_url("http://openobserve.monitoring:5080/api/default"),
            "http://openobserve.monitoring:5080/api/default/v1/traces"
        );
        assert_eq!(
            normalize_traces_url("http://openobserve:5080/api/default/v1/traces/"),
            "http://openobserve:5080/api/default/v1/traces"
        );
    }

    #[test]
    fn builds_valid_otlp_json_payload() {
        let audit = ToolCallAudit {
            tool_name: "alexa_announce".to_string(),
            outcome: "success",
            duration_ms: 42,
            start_time_ns: 1_700_000_000_000_000_000,
            end_time_ns: 1_700_000_000_042_000_000,
            protocol_version: "2025-03-26".to_string(),
            request_id: "req-1".to_string(),
            error_kind: None,
        };
        let payload = build_otlp_payload("alexa-mcp", &audit);
        let span = &payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "mcp.tools.call/alexa_announce");
        assert_eq!(span["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(span["spanId"].as_str().unwrap().len(), 16);
    }

    #[tokio::test]
    async fn emits_otlp_audit_to_http_collector() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
            req_text
        });

        let auditor = OtlpAuditor::new(
            Some(format!("http://{addr}/api/default")),
            vec![(
                "Authorization".to_string(),
                "Basic dGVzdDp0ZXN0".to_string(),
            )],
            "alexa-mcp".to_string(),
        );

        auditor.emit_tool_call_audit(ToolCallAudit {
            tool_name: "alexa_get_shopping_list".to_string(),
            outcome: "success",
            duration_ms: 15,
            start_time_ns: 1_700_000_000_000_000_000,
            end_time_ns: 1_700_000_000_015_000_000,
            protocol_version: "2025-03-26".to_string(),
            request_id: "req-42".to_string(),
            error_kind: None,
        });

        let received = server.await.unwrap();
        assert!(received.starts_with("POST /api/default/v1/traces HTTP/1.1"));
        assert!(received.contains("mcp.tools.call/alexa_get_shopping_list"));
    }
}
