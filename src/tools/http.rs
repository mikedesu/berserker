//! `http_fetch` — the network tool.
//!
//! Web traffic is **not** scope-gated (operator decision, 2026-10-23): this tool
//! fetches any URL, like `curl`. It owns two non-blocking conveniences: it
//! attaches the operator's self-ID header **when a handle is configured** (its
//! absence no longer refuses the request), and it **paces** requests per host
//! (default 6 req/s, `--rate 0` disables) so a loop can't trip a WAF or hammer a
//! target. Pacing never refuses — it only waits. Redirects are not followed, so
//! a 3xx to another host is surfaced to the model to fetch explicitly rather
//! than silently chased.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Deserialize;

use super::{Tool, ToolCtx, ToolError};
use crate::cred_broker::CredentialBroker;

pub struct HttpFetchTool {
    client: reqwest::Client,
    header_name: String,
    handle: Option<String>,
    dial: RateDial,
    last_hit: Mutex<HashMap<String, Instant>>,
    cred_broker: Arc<CredentialBroker>,
}

/// Minimum spacing between requests to one host for a given rate (requests per
/// second). `rate <= 0` means unlimited (no pacing).
fn interval_for(rate: f64) -> Duration {
    if rate > 0.0 {
        Duration::from_secs_f64(1.0 / rate)
    } else {
        Duration::ZERO
    }
}

/// A shared, mutable per-host pacing dial, stored as nanoseconds between requests
/// (`0` = unlimited). Cloneable and lock-free: `http_fetch` reads it on every
/// request, and under `--slayer` the `set_rate` tool writes it, so the agent can
/// retune its own pacing mid-run without a hard ceiling.
#[derive(Clone)]
pub struct RateDial(Arc<AtomicU64>);

impl RateDial {
    /// `rate` is requests/second per host (`<= 0` = unlimited).
    pub fn new(rate: f64) -> Self {
        RateDial(Arc::new(AtomicU64::new(
            interval_for(rate).as_nanos() as u64
        )))
    }
    /// The current minimum spacing between requests to one host.
    pub fn interval(&self) -> Duration {
        Duration::from_nanos(self.0.load(Ordering::Relaxed))
    }
    /// Retune the pacing to `rate` requests/second per host (`<= 0` = unlimited).
    pub fn set_rate(&self, rate: f64) {
        self.0
            .store(interval_for(rate).as_nanos() as u64, Ordering::Relaxed);
    }
    /// The current rate in requests/second (`0` = unlimited), for display.
    pub fn rate(&self) -> f64 {
        match self.0.load(Ordering::Relaxed) {
            0 => 0.0,
            nanos => Duration::from_nanos(nanos).as_secs_f64().recip(),
        }
    }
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
    /// The `dial` carries the per-host pacing (shared so `set_rate` can retune it).
    pub fn new(header_name: String, handle: Option<String>, dial: RateDial) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        HttpFetchTool {
            client,
            header_name,
            handle,
            dial,
            last_hit: Mutex::new(HashMap::new()),
            cred_broker: Arc::new(CredentialBroker::empty()),
        }
    }

    /// Attach a session [`CredentialBroker`] for host-allowlisted placeholder
    /// substitution and response secret scrubbing.
    pub fn with_cred_broker(mut self, cred_broker: Arc<CredentialBroker>) -> Self {
        self.cred_broker = cred_broker;
        self
    }

    /// Sleep as needed so requests to `host` are at least `min_interval` apart,
    /// reserving this request's slot so concurrent calls queue correctly. A zero
    /// interval (`--rate 0`) disables pacing entirely.
    async fn rate_limit(&self, host: &str) {
        let min_interval = self.dial.interval();
        if min_interval.is_zero() {
            return;
        }
        let wait = {
            let mut map = self.last_hit.lock().unwrap();
            let now = Instant::now();
            let wait = map
                .get(host)
                .map(|prev| min_interval.saturating_sub(now.saturating_duration_since(*prev)))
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
        "Make an HTTP request to any URL and return the status, content-type, and \
         body. Use freely for recon/OSINT (search engines, code search, cert logs, \
         docs) and for testing authorized targets. The bug-bounty self-ID header \
         is attached when configured; requests are paced per host (default ~6/s) \
         and redirects are not followed (fetch a 3xx Location explicitly)."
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
        let method = reqwest::Method::from_bytes(
            args.method
                .as_deref()
                .unwrap_or("GET")
                .to_uppercase()
                .as_bytes(),
        )
        .map_err(|_| ToolError::BadArgs("invalid HTTP method".into()))?;

        // Fail-closed placeholder substitution BEFORE pacing or sending any
        // network bytes onto the wire.
        let subst = self
            .cred_broker
            .substitute_http_fetch(&args.url, args.headers.as_ref(), args.body.as_deref())
            .map_err(|e| ToolError::Exec(self.cred_broker.scrub_output(&e.to_string())))?;

        self.rate_limit(&host).await;

        let mut req = self.client.request(method, subst.url);
        // Model-supplied headers first, minus any attempt to set the self-ID
        // header itself, then our authoritative self-ID header when configured.
        for (k, v) in subst.headers {
            if k.eq_ignore_ascii_case(&self.header_name) {
                continue;
            }
            req = req.header(k, v);
        }
        if let Some(handle) = self.handle.as_deref() {
            req = req.header(&self.header_name, handle);
        }
        if let Some(body) = subst.body {
            req = req.body(body);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| ToolError::Exec(self.cred_broker.scrub_output(&e.to_string())))?;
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
            .map_err(|e| ToolError::Exec(self.cred_broker.scrub_output(&e.to_string())))?;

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
        Ok(self.cred_broker.scrub_output(&out))
    }
}

/// `set_rate` — the slayer-only rate dial (see [`RateDial`]). Lets the agent retune
/// its own per-host `http_fetch` pacing mid-run: slow down on WAF heat, speed up when
/// a target is healthy. No hard ceiling — judgment-based. Registered only under
/// `--slayer`; without it the pacing is fixed at `--rate`.
pub struct SetRateTool {
    dial: RateDial,
}

impl SetRateTool {
    pub fn new(dial: RateDial) -> Self {
        SetRateTool { dial }
    }
}

#[derive(Deserialize)]
struct SetRateArgs {
    rate: f64,
}

#[async_trait]
impl Tool for SetRateTool {
    fn name(&self) -> &str {
        "set_rate"
    }
    fn description(&self) -> &str {
        "Retune your own HTTP request pacing (requests/second per host) for the rest \
         of the run. Lower it at the first sign of WAF heat or rate-limiting (429s, \
         challenges, slowdowns); raise it when the target is clearly healthy and you \
         need throughput. 0 = unlimited (no pacing). No hard cap — use judgment and \
         respect the operator's stated wishes; the default is ~6/s."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "rate": {"type": "number", "description": "Requests/second per host (>= 0; 0 = unlimited)."}
            },
            "required": ["rate"],
            "additionalProperties": false
        })
    }
    async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<String, ToolError> {
        let args: SetRateArgs =
            serde_json::from_value(args).map_err(|e| ToolError::BadArgs(e.to_string()))?;
        if !args.rate.is_finite() || args.rate < 0.0 {
            return Err(ToolError::BadArgs(
                "rate must be a finite number >= 0 (0 = unlimited)".into(),
            ));
        }
        self.dial.set_rate(args.rate);
        Ok(if args.rate == 0.0 {
            "HTTP pacing set to unlimited (no per-host delay).".to_string()
        } else {
            format!(
                "HTTP pacing set to {} request(s)/second per host.",
                args.rate
            )
        })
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

    #[test]
    fn interval_matches_rate() {
        assert_eq!(interval_for(6.0), Duration::from_secs_f64(1.0 / 6.0));
        assert_eq!(interval_for(2.0), Duration::from_millis(500));
        // 0 (or negative) disables pacing.
        assert!(interval_for(0.0).is_zero());
        assert!(interval_for(-1.0).is_zero());
    }

    #[tokio::test]
    async fn unlimited_rate_never_waits() {
        let tool = HttpFetchTool::new("X-Bug-Bounty".into(), None, RateDial::new(0.0));
        let start = Instant::now();
        tool.rate_limit("a.example").await;
        tool.rate_limit("a.example").await;
        assert!(
            start.elapsed() < Duration::from_millis(20),
            "rate 0 must not pace"
        );
    }

    #[tokio::test]
    async fn bad_url_is_bad_args() {
        // No handle configured is fine now (self-ID is not mandatory); a bad URL
        // still errors before any network.
        let tool = HttpFetchTool::new("X-Bug-Bounty".into(), None, RateDial::new(6.0));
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
            dial: RateDial::new(25.0), // 1/25s = 40ms spacing
            last_hit: Mutex::new(HashMap::new()),
            cred_broker: Arc::new(CredentialBroker::empty()),
        };
        let start = Instant::now();
        tool.rate_limit("a.example").await; // first: no wait
        tool.rate_limit("a.example").await; // second: waits ~40ms
        assert!(start.elapsed() >= Duration::from_millis(35));
    }

    #[test]
    fn rate_dial_reflects_set_rate() {
        let dial = RateDial::new(6.0);
        assert_eq!(dial.interval(), Duration::from_secs_f64(1.0 / 6.0));
        dial.set_rate(2.0);
        assert_eq!(dial.interval(), Duration::from_millis(500));
        dial.set_rate(0.0); // unlimited
        assert!(dial.interval().is_zero());
        assert_eq!(dial.rate(), 0.0);
    }

    #[test]
    fn rate_dial_is_shared_across_clones() {
        // A clone sees writes made through the original (shared Arc), so the
        // `set_rate` tool and `http_fetch` stay in sync.
        let a = RateDial::new(6.0);
        let b = a.clone();
        a.set_rate(1.0);
        assert_eq!(b.interval(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn set_rate_tool_updates_the_dial_and_validates() {
        let dial = RateDial::new(6.0);
        let tool = SetRateTool::new(dial.clone());
        // Valid rate ⇒ pacing updated.
        tool.execute(serde_json::json!({"rate": 2.0}), &ctx())
            .await
            .unwrap();
        assert_eq!(dial.interval(), Duration::from_millis(500));
        // 0 ⇒ unlimited.
        tool.execute(serde_json::json!({"rate": 0}), &ctx())
            .await
            .unwrap();
        assert!(dial.interval().is_zero());
        // Negative ⇒ BadArgs (dial left unchanged).
        let err = tool
            .execute(serde_json::json!({"rate": -1.0}), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::BadArgs(_)));
    }

    #[tokio::test]
    async fn cred_broker_substitutes_allowlisted_host_scrubs_echo_and_blocks_disallowed_before_wire()
     {
        use crate::cred_broker::{CredentialBroker, CredentialEntrySpec};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let wire_requests = Arc::new(Mutex::new(Vec::<String>::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits_clone = hits.clone();
        let wire_clone = wire_requests.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0_u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw_req = String::from_utf8_lossy(&buf[..n]).into_owned();
                wire_clone.lock().unwrap().push(raw_req.clone());
                // Echo back the incoming request so we also prove echoed secrets
                // are scrubbed from http_fetch's returned body!
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    raw_req.len(),
                    raw_req
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let broker = Arc::new(
            CredentialBroker::from_specs(
                vec![CredentialEntrySpec {
                    name: "api_key".into(),
                    env_var: Some("API_KEY".into()),
                    value_env: None,
                    allowed_hosts: vec!["127.0.0.1".into()],
                    header_name: None,
                }],
                |_| Some("s3cr3t-wire-token-77".into()),
            )
            .unwrap(),
        );
        let placeholder = broker.entries()[0].placeholder.clone();
        let tool = HttpFetchTool::new("X-Bug-Bounty".into(), None, RateDial::new(0.0))
            .with_cred_broker(broker);

        // 1) Non-allowlisted host (`localhost` when only `127.0.0.1` is allowlisted)
        //    must fail closed BEFORE opening any TCP connection!
        let err = tool
            .execute(
                serde_json::json!({
                    "url": format!("http://localhost:{}/steal", addr.port()),
                    "headers": { "Authorization": format!("Bearer {placeholder}") }
                }),
                &ctx(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not in allowed_hosts"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string().contains("s3cr3t-wire-token-77"),
            "error leaked secret: {err}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "non-allowlisted request must never connect on the wire"
        );

        // 2) Allowlisted host (`127.0.0.1`) receives the real secret on the wire,
        //    while the echoed response body returned to the model is scrubbed!
        let out = tool
            .execute(
                serde_json::json!({
                    "url": format!("http://{addr}/echo"),
                    "headers": { "Authorization": format!("Bearer {placeholder}") }
                }),
                &ctx(),
            )
            .await
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        {
            let seen = wire_requests.lock().unwrap();
            assert!(
                seen[0].contains("Bearer s3cr3t-wire-token-77"),
                "wire request missing real secret: {}",
                seen[0]
            );
            assert!(!seen[0].contains(&placeholder));
        }
        assert!(
            !out.contains("s3cr3t-wire-token-77"),
            "echoed secret must be scrubbed from http_fetch output: {out}"
        );
        assert!(out.contains("Bearer xxxxxxxxxxxxxxxxxxxx"));

        server.abort();
    }
}
