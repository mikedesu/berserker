//! `http_fetch` — the gated network tool.
//!
//! The scope allow/deny decision is made at the `authorize()` chokepoint (an
//! out-of-scope host is denied there). This tool owns the two mechanical parts
//! of the engagement rules: it **always** attaches the operator's self-ID header
//! (and refuses to run if no handle is configured — self-ID is mandatory), and
//! it **rate-limits** to ~2 req/s per host. Redirects are not followed, so a
//! 3xx to another host can't silently escape scope — the model sees the
//! `Location` and must fetch it explicitly (re-gated).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Deserialize;

use super::{Tool, ToolCtx, ToolError};

pub struct HttpFetchTool {
    client: reqwest::Client,
    header_name: String,
    handle: Option<String>,
    min_interval: Duration,
    last_hit: Mutex<HashMap<String, Instant>>,
}

#[derive(Deserialize)]
struct HttpArgs {
    url: String,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    headers: Option<HashMap<String, String>>,
    #[serde(default)]
    body: Option<String>,
}

impl HttpFetchTool {
    pub fn new(header_name: String, handle: Option<String>) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        HttpFetchTool {
            client,
            header_name,
            handle,
            min_interval: Duration::from_millis(500), // ~2 req/s
            last_hit: Mutex::new(HashMap::new()),
        }
    }

    /// Sleep as needed so requests to `host` are at least `min_interval` apart,
    /// reserving this request's slot so concurrent calls queue correctly.
    async fn rate_limit(&self, host: &str) {
        let wait = {
            let mut map = self.last_hit.lock().unwrap();
            let now = Instant::now();
            let wait = map
                .get(host)
                .map(|prev| {
                    self.min_interval
                        .saturating_sub(now.saturating_duration_since(*prev))
                })
                .unwrap_or_default();
            map.insert(host.to_string(), now + wait);
            wait
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[async_trait]
impl Tool for HttpFetchTool {
    fn name(&self) -> &str {
        "http_fetch"
    }
    fn description(&self) -> &str {
        "Make an HTTP request to an IN-SCOPE host and return the status, \
         content-type, and body. The bug-bounty self-ID header is attached \
         automatically; requests are rate-limited to ~2/s per host and redirects \
         are not followed."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Absolute URL to request."},
                "method": {"type": "string", "description": "HTTP method (default GET)."},
                "headers": {"type": "object", "description": "Extra request headers.", "additionalProperties": {"type": "string"}},
                "body": {"type": "string", "description": "Request body for POST/PUT/etc."}
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }
    async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: HttpArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        let url = reqwest::Url::parse(&args.url)
            .map_err(|e| ToolError::BadArgs(format!("invalid url: {e}")))?;
        let host = url
            .host_str()
            .ok_or_else(|| ToolError::BadArgs("url has no host".into()))?
            .to_string();
        // Self-ID is mandatory: refuse rather than send an unidentified request.
        let handle = self.handle.as_deref().ok_or_else(|| {
            ToolError::Exec(
                "no bug-bounty handle configured (self-ID is mandatory); set engagement.handle or --bb-handle".into(),
            )
        })?;
        let method = reqwest::Method::from_bytes(
            args.method
                .as_deref()
                .unwrap_or("GET")
                .to_uppercase()
                .as_bytes(),
        )
        .map_err(|_| ToolError::BadArgs("invalid HTTP method".into()))?;

        self.rate_limit(&host).await;

        let mut req = self.client.request(method, url);
        // Model-supplied headers first, minus any attempt to set the self-ID
        // header itself, then our authoritative self-ID header.
        if let Some(headers) = args.headers {
            for (k, v) in headers {
                if k.eq_ignore_ascii_case(&self.header_name) {
                    continue;
                }
                req = req.header(k, v);
            }
        }
        req = req.header(&self.header_name, handle);
        if let Some(body) = args.body {
            req = req.body(body);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| ToolError::Exec(e.to_string()))?;
        let status = resp.status();
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp
            .text()
            .await
            .map_err(|e| ToolError::Exec(e.to_string()))?;

        let mut out = format!("HTTP {}", status.as_u16());
        if let Some(reason) = status.canonical_reason() {
            out.push(' ');
            out.push_str(reason);
        }
        if !ctype.is_empty() {
            out.push_str("\ncontent-type: ");
            out.push_str(&ctype);
        }
        out.push_str("\n\n");
        out.push_str(&body);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{Tool, ToolCtx, ToolError};

    fn ctx() -> ToolCtx {
        ToolCtx {
            workdir: std::env::temp_dir(),
            shell: "sh".into(),
            default_timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn missing_handle_refuses_without_network() {
        let tool = HttpFetchTool::new("X-Bug-Bounty".into(), None);
        let err = tool
            .execute(serde_json::json!({"url": "http://example.com"}), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Exec(_)));
    }

    #[tokio::test]
    async fn bad_url_is_bad_args() {
        let tool = HttpFetchTool::new("X-Bug-Bounty".into(), Some("evildojo".into()));
        let err = tool
            .execute(serde_json::json!({"url": "not a url"}), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::BadArgs(_)));
    }

    #[tokio::test]
    async fn rate_limit_spaces_requests_per_host() {
        let tool = HttpFetchTool {
            client: reqwest::Client::new(),
            header_name: "X-Bug-Bounty".into(),
            handle: Some("h".into()),
            min_interval: Duration::from_millis(40),
            last_hit: Mutex::new(HashMap::new()),
        };
        let start = Instant::now();
        tool.rate_limit("a.example").await; // first: no wait
        tool.rate_limit("a.example").await; // second: waits ~40ms
        assert!(start.elapsed() >= Duration::from_millis(35));
    }
}
