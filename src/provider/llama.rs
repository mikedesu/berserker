//! Runtime discovery for a local llama.cpp `llama-server`.
//!
//! A llama.cpp launch decides both the public model alias and the allocated
//! context window. A bare `--llama` therefore resolves those values once, before
//! the UI or provider is built, instead of baking a particular GGUF into
//! Berserker's configuration.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, Url, redirect::Policy};
use serde::Deserialize;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Values learned from llama-server. `context_window` is `None` when the
/// operator supplied an explicit context, or when the server omitted context
/// metadata and the caller should retain its profile fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamaRuntime {
    pub base_url: String,
    pub model: String,
    pub context_window: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ModelInfo>,
}

#[derive(Debug, Deserialize)]
struct ModelInfo {
    id: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    meta: Option<ModelMeta>,
}

#[derive(Debug, Default, Deserialize)]
struct ModelMeta {
    n_ctx: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PropsResponse {
    default_generation_settings: Option<GenerationSettings>,
}

#[derive(Debug, Deserialize)]
struct GenerationSettings {
    n_ctx: Option<u64>,
}

/// Accept either a llama-server root (`http://host:port`) or its OpenAI API
/// root (`http://host:port/v1`) and return one canonical API base.
pub fn normalize_base_url(raw: &str) -> Result<String> {
    let raw = raw.trim();
    ensure!(!raw.is_empty(), "llama-server base URL cannot be empty");
    let mut url = Url::parse(raw).with_context(|| format!("invalid llama-server URL '{raw}'"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "llama-server URL must use http or https: '{raw}'"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "llama-server base URL cannot contain a query or fragment: '{raw}'"
    );

    let path = url.path().trim_end_matches('/');
    let api_path = if path.is_empty() {
        "/v1".to_string()
    } else if path.ends_with("/v1") {
        path.to_string()
    } else {
        format!("{path}/v1")
    };
    url.set_path(&api_path);
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Resolve the model alias and/or context window from llama-server. When both
/// values were explicitly configured, this only normalizes the base URL and
/// performs no network request.
pub async fn resolve_runtime(
    base_url: &str,
    configured_model: &str,
    discover_model: bool,
    discover_context_window: bool,
    api_key: Option<&str>,
) -> Result<LlamaRuntime> {
    let base_url = normalize_base_url(base_url)?;
    if !discover_model && !discover_context_window {
        return Ok(LlamaRuntime {
            base_url,
            model: configured_model.to_string(),
            context_window: None,
        });
    }

    let client = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .context("building llama-server discovery client")?;
    let models_url = format!("{base_url}/models");
    let response = send_get(&client, &models_url, api_key)
        .await
        .with_context(|| {
            format!(
                "connecting to llama-server at {models_url}; start the server or pass --base-url"
            )
        })?;
    let models: ModelsResponse = serde_json::from_str(&response).with_context(|| {
        format!(
            "parsing llama-server model inventory from {models_url}; verify --base-url points to llama-server"
        )
    })?;
    let requested = (!discover_model).then_some(configured_model);
    let selected = select_model(&models.data, requested, &models_url)?;
    let model = if discover_model {
        selected.id.clone()
    } else {
        configured_model.to_string()
    };

    let context_window = if discover_context_window {
        match selected
            .meta
            .as_ref()
            .and_then(|meta| meta.n_ctx)
            .filter(|value| *value > 0)
        {
            Some(value) => Some(value),
            None => {
                let props_url = props_url(&base_url)?;
                discover_props_context(&client, &props_url, api_key).await
            }
        }
    } else {
        None
    };

    Ok(LlamaRuntime {
        base_url,
        model,
        context_window,
    })
}

async fn discover_props_context(
    client: &Client,
    props_url: &str,
    api_key: Option<&str>,
) -> Option<u64> {
    let body = match send_get(client, props_url, api_key).await {
        Ok(body) => body,
        Err(error) => {
            tracing::warn!(
                url = props_url,
                %error,
                "llama-server context metadata unavailable; using the configured/profile fallback"
            );
            return None;
        }
    };
    let props: PropsResponse = match serde_json::from_str(&body) {
        Ok(props) => props,
        Err(error) => {
            tracing::warn!(
                url = props_url,
                %error,
                "invalid llama-server context metadata; using the configured/profile fallback"
            );
            return None;
        }
    };
    let context = props
        .default_generation_settings
        .and_then(|settings| settings.n_ctx)
        .filter(|value| *value > 0);
    if context.is_none() {
        tracing::warn!(
            url = props_url,
            "llama-server omitted a usable context window; using the configured/profile fallback"
        );
    }
    context
}

fn select_model<'a>(
    models: &'a [ModelInfo],
    requested: Option<&str>,
    models_url: &str,
) -> Result<&'a ModelInfo> {
    if models.is_empty() {
        bail!(
            "llama-server reported no active models at {models_url}; wait for it to finish loading or pass --base-url"
        );
    }

    if let Some(requested) = requested {
        return models
            .iter()
            .find(|model| {
                model.id == requested || model.aliases.iter().any(|alias| alias == requested)
            })
            .ok_or_else(|| {
                let available = model_names(models);
                anyhow!(
                    "configured llama model '{requested}' is not served at {models_url} (available: {available}); change --model or --base-url"
                )
            });
    }

    if models.len() != 1 {
        let available = model_names(models);
        bail!(
            "llama-server reported multiple active models at {models_url} ({available}); select one with --model"
        );
    }
    Ok(&models[0])
}

fn model_names(models: &[ModelInfo]) -> String {
    models
        .iter()
        .map(|model| model.id.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn props_url(api_base: &str) -> Result<String> {
    let mut url = Url::parse(api_base).context("parsing normalized llama-server URL")?;
    let path = url
        .path()
        .strip_suffix("/v1")
        .ok_or_else(|| anyhow!("normalized llama-server URL is missing /v1"))?;
    url.set_path(&format!("{path}/props"));
    Ok(url.to_string())
}

async fn send_get(client: &Client, url: &str, api_key: Option<&str>) -> Result<String> {
    let mut request = client.get(url);
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.text().await.context("reading response body")?;
    if !status.is_success() {
        let excerpt: String = body.chars().take(512).collect();
        bail!("GET {url} returned HTTP {status}: {excerpt}");
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    use futures_util::StreamExt;

    use super::*;
    use crate::provider::{
        FinishReason, Message, OpenAiCompatible, Provider, StreamEvent, ToolChoice, ToolSpec,
    };

    fn capture_server(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (content_type, body) in responses {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 2048];
                loop {
                    let read = socket.read(&mut chunk).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&chunk[..read]);
                    if let Some(header_end) =
                        bytes.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&bytes[..header_end + 4]);
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= header_end + 4 + content_len {
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8(bytes).unwrap());
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(reply.as_bytes()).unwrap();
            }
            requests
        });
        (format!("http://{address}"), handle)
    }

    fn models(json: &str) -> ModelsResponse {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn normalizes_server_root_and_v1_base() {
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8081").unwrap(),
            "http://127.0.0.1:8081/v1"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8081/v1/").unwrap(),
            "http://127.0.0.1:8081/v1"
        );
        assert_eq!(
            normalize_base_url("https://host/llama").unwrap(),
            "https://host/llama/v1"
        );
        assert!(normalize_base_url("file:///tmp/server").is_err());
        assert!(normalize_base_url("http://host?model=x").is_err());
    }

    #[tokio::test]
    async fn discovers_alias_context_and_sends_optional_bearer_key() {
        let (base, server) = capture_server(vec![(
            "application/json",
            r#"{"object":"list","data":[{"id":"qwen4-sec-v7","aliases":["qwen4-sec-v7"],"meta":{"n_ctx":1048576}}]}"#,
        )]);
        let runtime = resolve_runtime(&base, "auto", true, true, Some("local-secret"))
            .await
            .unwrap();
        assert_eq!(runtime.base_url, format!("{base}/v1"));
        assert_eq!(runtime.model, "qwen4-sec-v7");
        assert_eq!(runtime.context_window, Some(1_048_576));

        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("GET /v1/models HTTP/1.1\r\n"));
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer local-secret\r\n")
        );
    }

    #[tokio::test]
    async fn falls_back_to_props_for_older_context_metadata() {
        let (base, server) = capture_server(vec![
            (
                "application/json",
                r#"{"data":[{"id":"qwen4-unsloth","meta":{}}]}"#,
            ),
            (
                "application/json",
                r#"{"default_generation_settings":{"n_ctx":2097152}}"#,
            ),
        ]);
        let runtime = resolve_runtime(&format!("{base}/v1"), "auto", true, true, None)
            .await
            .unwrap();
        assert_eq!(runtime.model, "qwen4-unsloth");
        assert_eq!(runtime.context_window, Some(2_097_152));

        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("GET /v1/models HTTP/1.1\r\n"));
        assert!(requests[1].starts_with("GET /props HTTP/1.1\r\n"));
    }

    #[tokio::test]
    async fn missing_context_metadata_signals_the_profile_fallback() {
        let (base, server) = capture_server(vec![
            (
                "application/json",
                r#"{"data":[{"id":"qwen4-sec-v7","meta":{}}]}"#,
            ),
            ("application/json", r#"{}"#),
        ]);
        let runtime = resolve_runtime(&base, "auto", true, true, None)
            .await
            .unwrap();
        assert_eq!(runtime.model, "qwen4-sec-v7");
        assert_eq!(runtime.context_window, None);
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn discovered_alias_drives_a_native_tool_reasoning_chat_request() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":2,\"total_tokens\":11}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base, server) = capture_server(vec![
            (
                "application/json",
                r#"{"data":[{"id":"qwen4-sec-v7","meta":{"n_ctx":1048576}}]}"#,
            ),
            ("text/event-stream", sse),
        ]);
        let runtime = resolve_runtime(&base, "auto", true, true, None)
            .await
            .unwrap();
        let provider = OpenAiCompatible::new(runtime.base_url, runtime.model, None);
        let tools = vec![ToolSpec::function(
            "shell",
            "run a command",
            serde_json::json!({"type": "object"}),
        )];
        let mut stream = provider
            .chat_stream(&[Message::user("inspect")], &tools, ToolChoice::Auto)
            .await
            .unwrap();
        let mut saw_reasoning = false;
        let mut saw_content = false;
        let mut saw_finish = false;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                StreamEvent::Reasoning(text) if text == "think" => saw_reasoning = true,
                StreamEvent::Content(text) if text == "done" => saw_content = true,
                StreamEvent::Finish(FinishReason::Stop) => saw_finish = true,
                _ => {}
            }
        }
        assert!(saw_reasoning && saw_content && saw_finish);

        let requests = server.join().unwrap();
        assert!(requests[1].starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        let body = requests[1].split_once("\r\n\r\n").unwrap().1;
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["model"], "qwen4-sec-v7");
        assert_eq!(body["tools"][0]["function"]["name"], "shell");
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert!(body.get("reasoning_effort").is_none());
    }

    #[tokio::test]
    async fn explicit_model_and_context_skip_network() {
        let runtime = resolve_runtime("http://127.0.0.1:65534", "fixed-alias", false, false, None)
            .await
            .unwrap();
        assert_eq!(runtime.base_url, "http://127.0.0.1:65534/v1");
        assert_eq!(runtime.model, "fixed-alias");
        assert_eq!(runtime.context_window, None);
    }

    #[test]
    fn bare_discovery_refuses_zero_or_multiple_models() {
        let empty = models(r#"{"data":[]}"#);
        assert!(
            select_model(&empty.data, None, "http://server/v1/models")
                .unwrap_err()
                .to_string()
                .contains("no active models")
        );

        let many =
            models(r#"{"data":[{"id":"one","meta":{"n_ctx":1}},{"id":"two","meta":{"n_ctx":2}}]}"#);
        let error = select_model(&many.data, None, "http://server/v1/models")
            .unwrap_err()
            .to_string();
        assert!(error.contains("multiple active models"));
        assert!(error.contains("--model"));
    }

    #[test]
    fn explicit_model_can_match_an_advertised_alias() {
        let inventory = models(
            r#"{"data":[{"id":"weights.gguf","aliases":["qwen4-sec-v7"],"meta":{"n_ctx":1048576}}]}"#,
        );
        let selected = select_model(
            &inventory.data,
            Some("qwen4-sec-v7"),
            "http://server/v1/models",
        )
        .unwrap();
        assert_eq!(selected.id, "weights.gguf");
    }
}
