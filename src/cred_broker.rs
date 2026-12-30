//! Placeholder credential broker and optional loopback HTTP proxy (Slice C6).
//!
//! Isolates managed secrets configured in `~/.config/berserker/credentials.toml`
//! so raw secret bytes never enter `shell` child environment variables, model
//! tool transcripts, or terminal output:
//!
//! - The credentials config file enforces the same fail-closed `0600` regular-file
//!   (non-symlink, TOCTOU `(dev, ino)` verified) check used for `~/.config/berserker/env`.
//! - Each resolved credential gets a per-session opaque placeholder token
//!   `BSK_CRED_<NAME>_<16HEX>`.
//! - `shell` children receive only the placeholder token in `env_var` (any distinct
//!   `value_env` host variable is stripped via `env_remove`), and every real secret
//!   is registered in [`crate::redact::Redactor`] plus scrubbed from tool output.
//! - Outbound substitution happens only at two controlled egress points:
//!   1. [`crate::tools::http::HttpFetchTool`] (`http_fetch`).
//!   2. [`CredProxyServer`] (`--cred-proxy`, bound to `127.0.0.1:0` with
//!      `HTTP_PROXY` / `http_proxy` exported to `shell` children).
//!
//!   Both enforce strict exact or `*.domain` host allowlists (plus optional
//!   `header_name` confinement) and fail closed before any network bytes leave
//!   the process on mismatch.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read as _;
use std::net::{Ipv6Addr, SocketAddr};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use directories::ProjectDirs;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::redact::{REDACT_GLYPH, RedactionChannel, Redactor};

const MAX_PROXY_HEADER_BYTES: usize = 64 * 1024;
const MAX_PROXY_BODY_BYTES: usize = 16 * 1024 * 1024;

/// On-disk TOML schema for `~/.config/berserker/credentials.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CredentialsFile {
    #[serde(default, alias = "credential")]
    pub credentials: Vec<CredentialEntrySpec>,
}

/// One credential declaration in `credentials.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct CredentialEntrySpec {
    /// Logical identifier (ASCII alphanumeric + `_`), embedded uppercased in
    /// `BSK_CRED_<NAME>_<16HEX>`.
    pub name: String,
    /// Environment variable exposed to `shell` children with the placeholder value.
    /// When `value_env` is omitted, also names the host env var holding the real secret.
    #[serde(default)]
    pub env_var: Option<String>,
    /// Optional host environment variable from which to read the real secret.
    /// When `env_var` is omitted, also serves as the child env var name.
    /// When distinct from `env_var`, `value_env` is stripped from `shell` children.
    #[serde(default)]
    pub value_env: Option<String>,
    /// Allowlisted destination hosts (`exact.host` or `*.domain` suffix match).
    pub allowed_hosts: Vec<String>,
    /// Optional HTTP header confinement: when set, the placeholder may only appear
    /// inside this HTTP request header (case-insensitive), never in URL, body, or
    /// other headers.
    #[serde(default)]
    pub header_name: Option<String>,
}

/// Validated host allowlist rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    /// Case-insensitive exact hostname or canonical IP literal (no brackets/port).
    Exact(String),
    /// Leading-dot suffix (`.example.com` for `*.example.com`), matching one or
    /// more subdomain labels (`api.example.com`, `a.b.example.com`) but never
    /// the bare root (`example.com`) or lookalikes (`evil-example.com`,
    /// `example.com.evil.test`).
    WildcardSuffix(String),
}

impl HostPattern {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("credential allowed_hosts pattern must not be empty");
        }
        if trimmed.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '@' | '%')
        }) {
            bail!("invalid characters in credential allowed_hosts pattern '{trimmed}'");
        }
        if let Some(rest) = trimmed.strip_prefix("*.") {
            if rest.is_empty()
                || rest.contains('*')
                || rest.contains(':')
                || rest.starts_with('.')
                || rest.ends_with('.')
                || rest.contains("..")
            {
                bail!("invalid wildcard host pattern '{trimmed}' (expected '*.domain.tld')");
            }
            if !is_valid_dns_name(rest) {
                bail!("invalid domain in wildcard host pattern '{trimmed}'");
            }
            return Ok(HostPattern::WildcardSuffix(format!(
                ".{}",
                rest.to_ascii_lowercase()
            )));
        }
        if trimmed.contains('*') {
            bail!(
                "unsupported wildcard in host pattern '{trimmed}' (only leading '*.domain' is allowed)"
            );
        }
        if let Some(ipv6) = parse_ipv6_host(trimmed) {
            return Ok(HostPattern::Exact(ipv6));
        }
        if trimmed.contains(':') {
            bail!("host pattern '{trimmed}' must not include a ':port' suffix (match hosts only)");
        }
        if trimmed.starts_with('.') || trimmed.ends_with('.') || trimmed.contains("..") {
            bail!("invalid host pattern '{trimmed}'");
        }
        if trimmed.parse::<std::net::Ipv4Addr>().is_ok() || is_valid_dns_name(trimmed) {
            return Ok(HostPattern::Exact(trimmed.to_ascii_lowercase()));
        }
        bail!("invalid host pattern '{trimmed}'")
    }

    pub fn matches_normalized(&self, normalized_host: &str) -> bool {
        match self {
            HostPattern::Exact(exact) => normalized_host == exact,
            HostPattern::WildcardSuffix(dot_suffix) => {
                if !normalized_host.ends_with(dot_suffix.as_str())
                    || normalized_host.len() <= dot_suffix.len()
                {
                    return false;
                }
                let prefix = &normalized_host[..normalized_host.len() - dot_suffix.len()];
                !prefix.is_empty()
                    && !prefix.starts_with('.')
                    && !prefix.ends_with('.')
                    && !prefix.contains("..")
            }
        }
    }
}

fn is_valid_dns_name(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return false;
        }
    }
    true
}

fn parse_ipv6_host(raw: &str) -> Option<String> {
    let candidate = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    candidate
        .parse::<Ipv6Addr>()
        .ok()
        .map(|addr| addr.to_string().to_ascii_lowercase())
}

/// Normalize a request host (from `Url::host_str()` or an HTTP `Host` header
/// stripped of `:port`) for strict allowlist comparison. Returns `None` on
/// malformed, percent-encoded, or userinfo-tainted inputs.
pub fn normalize_request_host(raw_host: &str) -> Option<String> {
    if raw_host.is_empty()
        || raw_host.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '@' | '%')
        })
    {
        return None;
    }
    if let Some(ipv6) = parse_ipv6_host(raw_host) {
        return Some(ipv6);
    }
    if raw_host.contains(':')
        || raw_host.starts_with('.')
        || raw_host.ends_with('.')
        || raw_host.contains("..")
    {
        return None;
    }
    Some(raw_host.to_ascii_lowercase())
}

/// Strip an optional `:port` from an HTTP `Host` header value and normalize the host.
fn normalize_host_header(host_header: &str) -> Option<String> {
    let trimmed = host_header.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (ipv6_body, after) = rest.split_once(']')?;
        if !after.is_empty() {
            let port_str = after.strip_prefix(':')?;
            if port_str.is_empty() || !port_str.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
        }
        return ipv6_body
            .parse::<Ipv6Addr>()
            .ok()
            .map(|a| a.to_string().to_ascii_lowercase());
    }
    let host_part = match trimmed.rsplit_once(':') {
        Some((h, port))
            if !h.contains(':') && !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) =>
        {
            h
        }
        Some(_) => return None,
        None => trimmed,
    };
    normalize_request_host(host_part)
}

/// One active session credential managed by [`CredentialBroker`].
#[derive(Clone)]
pub struct ManagedCredential {
    pub name: String,
    pub child_env_var: String,
    pub source_env_var: String,
    pub placeholder: String,
    real_secret: String,
    allowed_hosts: Vec<HostPattern>,
    pub header_name: Option<String>,
}

impl fmt::Debug for ManagedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManagedCredential")
            .field("name", &self.name)
            .field("child_env_var", &self.child_env_var)
            .field("source_env_var", &self.source_env_var)
            .field("placeholder", &self.placeholder)
            .field("real_secret", &"[REDACTED]")
            .field("allowed_hosts", &self.allowed_hosts)
            .field("header_name", &self.header_name)
            .finish()
    }
}

impl ManagedCredential {
    pub fn allows_host(&self, normalized_host: &str) -> bool {
        self.allowed_hosts
            .iter()
            .any(|pat| pat.matches_normalized(normalized_host))
    }
}

/// Fail-closed substitution error returned before any network bytes are sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredBrokerError {
    #[error("invalid request URL for credential substitution: {0}")]
    InvalidUrl(String),
    #[error(
        "credential broker refused placeholder for '{cred_name}': target host '{host}' is not in allowed_hosts"
    )]
    HostMismatch { cred_name: String, host: String },
    #[error(
        "credential broker refused request: Host header '{header_host}' does not match URL host '{url_host}'"
    )]
    HostHeaderMismatch {
        url_host: String,
        header_host: String,
    },
    #[error(
        "credential broker refused placeholder for '{cred_name}': restricted to HTTP header '{expected_header}', found in {location}"
    )]
    HeaderRestricted {
        cred_name: String,
        expected_header: String,
        location: String,
    },
    #[error("credential broker refused placeholder in HTTP header name")]
    PlaceholderInHeaderName,
    #[error(
        "credential broker refused substitution for '{cred_name}': substituted value shifted URL authority or contained invalid header bytes"
    )]
    UnsafeSubstitution { cred_name: String },
}

/// Validated, secret-substituted HTTP request components ready for wire transmission.
pub struct SubstitutedHttpFetch {
    pub url: reqwest::Url,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// Validated, secret-substituted raw HTTP proxy request components.
pub struct SubstitutedProxyRequest {
    pub url: reqwest::Url,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Session-scoped credential broker holding active placeholder mappings.
#[derive(Debug, Clone, Default)]
pub struct CredentialBroker {
    entries: Vec<ManagedCredential>,
    /// Unresolved `source_env_var` names from `credentials.toml` that should still
    /// be stripped from child `shell` environments defensively.
    strip_env_vars: Vec<String>,
}

/// Default path to `credentials.toml`: `$BERSERKER_CREDENTIALS_FILE` if set,
/// otherwise `~/.config/berserker/credentials.toml`.
pub fn default_credentials_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BERSERKER_CREDENTIALS_FILE")
        && !p.is_empty()
    {
        return Some(PathBuf::from(p));
    }
    ProjectDirs::from("", "evildojo", "berserker").map(|d| d.config_dir().join("credentials.toml"))
}

fn is_valid_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_valid_cred_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Read a private (`0600`, regular non-symlink file) UTF-8 config file fail-closed,
/// verifying `(dev, ino)` between `symlink_metadata` and the opened descriptor on
/// Unix to eliminate TOCTOU symlink swaps.
fn read_private_regular_file(path: &Path) -> Result<String> {
    let sym_meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("stat credentials file {}", path.display()))?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        bail!(
            "credentials file {} must be a regular file, not a symlink",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = sym_meta.permissions().mode();
        if (mode & 0o077) != 0 {
            bail!(
                "credentials file {} has overly broad permissions {:04o} (must be 0600; run: chmod 600 {})",
                path.display(),
                mode & 0o777,
                path.display()
            );
        }
    }

    let mut file = std::fs::File::open(path)
        .with_context(|| format!("opening credentials file {}", path.display()))?;
    let open_meta = file
        .metadata()
        .with_context(|| format!("fstat credentials file {}", path.display()))?;
    if open_meta.file_type().is_symlink() || !open_meta.is_file() {
        bail!(
            "credentials file {} changed to a non-regular file during open",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if sym_meta.dev() != open_meta.dev() || sym_meta.ino() != open_meta.ino() {
            bail!(
                "credentials file {} inode changed during open (refusing potential symlink swap)",
                path.display()
            );
        }
        let mode = open_meta.permissions().mode();
        if (mode & 0o077) != 0 {
            bail!(
                "credentials file {} has overly broad permissions {:04o} (must be 0600)",
                path.display(),
                mode & 0o777
            );
        }
    }

    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .with_context(|| format!("reading credentials file {}", path.display()))?;
    Ok(contents)
}

impl CredentialBroker {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[ManagedCredential] {
        &self.entries
    }

    /// Load `credentials.toml` if present; returns an empty broker ONLY when the
    /// file does not exist (`ErrorKind::NotFound`). Any existing file with bad
    /// permissions, a symlink, or malformed schema fails closed with `Err`.
    pub fn load_optional_from_path(
        path: &Path,
        get_env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::empty()),
            Err(e) => Err(anyhow!(
                "failed to stat credentials file {}: {e}",
                path.display()
            )),
            Ok(_) => Self::load_from_path(path, get_env),
        }
    }

    /// Load and validate a `0600` regular non-symlink `credentials.toml` file,
    /// resolving real secret values from `get_env`.
    pub fn load_from_path(path: &Path, get_env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let text = read_private_regular_file(path)?;
        let parsed: CredentialsFile = toml::from_str(&text)
            .with_context(|| format!("parsing credentials file {}", path.display()))?;
        Self::from_specs(parsed.credentials, get_env)
    }

    /// Build a session broker from parsed specs and an environment lookup closure.
    pub fn from_specs(
        specs: Vec<CredentialEntrySpec>,
        get_env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let mut seen_names = HashSet::new();
        let mut seen_child_vars = HashSet::new();
        let mut seen_placeholders = HashSet::new();
        let mut entries = Vec::new();
        let mut strip_env_vars = Vec::new();

        for spec in specs {
            let name = spec.name.trim();
            if !is_valid_cred_name(name) {
                bail!(
                    "invalid credential name '{}' (must be non-empty ASCII alphanumeric or '_')",
                    spec.name
                );
            }
            let upper_name = name.to_ascii_uppercase();
            if !seen_names.insert(upper_name.clone()) {
                bail!("duplicate credential name '{name}' in credentials.toml");
            }

            let env_var = spec
                .env_var
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let value_env = spec
                .value_env
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(ev) = env_var
                && !is_valid_identifier(ev)
            {
                bail!("invalid env_var '{ev}' for credential '{name}'");
            }
            if let Some(ve) = value_env
                && !is_valid_identifier(ve)
            {
                bail!("invalid value_env '{ve}' for credential '{name}'");
            }
            let (child_env_var, source_env_var) = match (env_var, value_env) {
                (Some(ev), Some(ve)) => (ev.to_string(), ve.to_string()),
                (Some(ev), None) => (ev.to_string(), ev.to_string()),
                (None, Some(ve)) => (ve.to_string(), ve.to_string()),
                (None, None) => {
                    bail!("credential '{name}' must specify `env_var` and/or `value_env`")
                }
            };
            if !seen_child_vars.insert(child_env_var.clone()) {
                bail!("duplicate child env_var '{child_env_var}' in credentials.toml");
            }

            if spec.allowed_hosts.is_empty() {
                bail!("credential '{name}' must specify at least one host in `allowed_hosts`");
            }
            let mut allowed_hosts = Vec::with_capacity(spec.allowed_hosts.len());
            for raw_host in &spec.allowed_hosts {
                allowed_hosts.push(
                    HostPattern::parse(raw_host)
                        .with_context(|| format!("in credential '{name}'"))?,
                );
            }

            let header_name = match spec
                .header_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(h) => {
                    reqwest::header::HeaderName::from_bytes(h.as_bytes()).with_context(|| {
                        format!("invalid header_name '{h}' in credential '{name}'")
                    })?;
                    Some(h.to_string())
                }
                None => None,
            };

            let Some(real_secret) = get_env(&source_env_var).filter(|v| !v.is_empty()) else {
                strip_env_vars.push(source_env_var);
                continue;
            };

            let placeholder = loop {
                let rand_64 = Uuid::new_v4().as_u128() as u64;
                let candidate = format!("BSK_CRED_{upper_name}_{rand_64:016X}");
                if candidate != real_secret && seen_placeholders.insert(candidate.clone()) {
                    break candidate;
                }
            };

            entries.push(ManagedCredential {
                name: upper_name,
                child_env_var,
                source_env_var,
                placeholder,
                real_secret,
                allowed_hosts,
                header_name,
            });
        }

        Ok(CredentialBroker {
            entries,
            strip_env_vars,
        })
    }

    /// Iterator over resolved real secret values for redactor registration.
    pub fn real_secrets(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.real_secret.as_str())
    }

    /// Register all real secrets in `redactor` so echoed responses or terminal
    /// output are scrubbed fail-closed.
    pub fn register_with_redactor(&self, redactor: &Redactor) {
        redactor.register_secrets(self.real_secrets());
    }

    /// Register all real secrets on a [`RedactionChannel`].
    pub fn register_with_channel(&self, channel: &RedactionChannel) {
        channel.register_secrets(self.real_secrets());
    }

    /// Configure a child `shell` command so raw secrets are stripped from the
    /// child environment and replaced exclusively by session placeholders
    /// (plus `HTTP_PROXY` / `http_proxy` when `--cred-proxy` is active).
    pub fn apply_to_command(&self, cmd: &mut tokio::process::Command, proxy_url: Option<&str>) {
        for var in &self.strip_env_vars {
            cmd.env_remove(var);
        }
        for entry in &self.entries {
            cmd.env_remove(&entry.source_env_var);
            cmd.env(&entry.child_env_var, &entry.placeholder);
        }
        if let Some(url) = proxy_url {
            cmd.env("HTTP_PROXY", url);
            cmd.env("http_proxy", url);
        }
    }

    /// Scrub any occurrence of a managed real secret from tool output or error
    /// strings with equal-length [`REDACT_GLYPH`] runs (single-pass, longest-first).
    pub fn scrub_output(&self, text: &str) -> String {
        if self.entries.is_empty() || text.is_empty() {
            return text.to_string();
        }
        let mut spans: Vec<(Range<usize>, usize)> = Vec::new();
        for entry in &self.entries {
            let secret = entry.real_secret.as_str();
            if secret.is_empty() {
                continue;
            }
            let char_len = secret.chars().count();
            let mut offset = 0;
            while let Some(rel) = text[offset..].find(secret) {
                let start = offset + rel;
                let end = start + secret.len();
                spans.push((start..end, char_len));
                offset = end;
            }
        }
        if spans.is_empty() {
            return text.to_string();
        }
        spans.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.start.cmp(&b.start)));
        let mut selected: Vec<(Range<usize>, usize)> = Vec::new();
        for span in spans {
            if !selected
                .iter()
                .any(|(r, _)| r.start < span.0.end && span.0.start < r.end)
            {
                selected.push(span);
            }
        }
        selected.sort_by_key(|(r, _)| r.start);
        let mut out = String::with_capacity(text.len());
        let mut prev = 0;
        for (range, char_len) in selected {
            out.push_str(&text[prev..range.start]);
            out.push_str(&REDACT_GLYPH.repeat(char_len));
            prev = range.end;
        }
        out.push_str(&text[prev..]);
        out
    }

    fn contains_any_placeholder_bytes(&self, bytes: &[u8]) -> bool {
        self.entries.iter().any(|e| {
            let needle = e.placeholder.as_bytes();
            !needle.is_empty()
                && bytes.len() >= needle.len()
                && bytes.windows(needle.len()).any(|w| w == needle)
        })
    }

    fn substitute_str_for_host(
        &self,
        input: &str,
        normalized_host: Option<&str>,
        raw_host_label: &str,
        header_context: Option<&str>,
        location_desc: &str,
    ) -> Result<(String, Vec<String>), CredBrokerError> {
        if self.entries.is_empty() || input.is_empty() {
            return Ok((input.to_string(), Vec::new()));
        }
        let mut matches: Vec<(Range<usize>, &ManagedCredential)> = Vec::new();
        for entry in &self.entries {
            let ph = entry.placeholder.as_str();
            let mut offset = 0;
            while let Some(rel) = input[offset..].find(ph) {
                let start = offset + rel;
                let end = start + ph.len();
                matches.push((start..end, entry));
                offset = end;
            }
        }
        if matches.is_empty() {
            return Ok((input.to_string(), Vec::new()));
        }

        matches.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.start.cmp(&b.start)));
        let mut selected: Vec<(Range<usize>, &ManagedCredential)> = Vec::new();
        for m in matches {
            if !selected
                .iter()
                .any(|(r, _)| r.start < m.0.end && m.0.start < r.end)
            {
                selected.push(m);
            }
        }
        selected.sort_by_key(|(r, _)| r.start);

        let mut touched = Vec::new();
        for (_, cred) in &selected {
            let Some(norm_host) = normalized_host else {
                return Err(CredBrokerError::HostMismatch {
                    cred_name: cred.name.clone(),
                    host: raw_host_label.to_string(),
                });
            };
            if !cred.allows_host(norm_host) {
                return Err(CredBrokerError::HostMismatch {
                    cred_name: cred.name.clone(),
                    host: raw_host_label.to_string(),
                });
            }
            if let Some(expected_hdr) = cred.header_name.as_deref() {
                let allowed_here = header_context
                    .is_some_and(|actual_hdr| actual_hdr.eq_ignore_ascii_case(expected_hdr));
                if !allowed_here {
                    return Err(CredBrokerError::HeaderRestricted {
                        cred_name: cred.name.clone(),
                        expected_header: expected_hdr.to_string(),
                        location: location_desc.to_string(),
                    });
                }
            }
            touched.push(cred.name.clone());
        }

        let mut out = String::with_capacity(input.len());
        let mut prev = 0;
        for (range, cred) in selected {
            out.push_str(&input[prev..range.start]);
            out.push_str(&cred.real_secret);
            prev = range.end;
        }
        out.push_str(&input[prev..]);
        Ok((out, touched))
    }

    fn substitute_bytes_for_host(
        &self,
        input: &[u8],
        normalized_host: Option<&str>,
        raw_host_label: &str,
        location_desc: &str,
    ) -> Result<Vec<u8>, CredBrokerError> {
        if self.entries.is_empty() || input.is_empty() {
            return Ok(input.to_vec());
        }
        let mut matches: Vec<(Range<usize>, &ManagedCredential)> = Vec::new();
        for entry in &self.entries {
            let ph = entry.placeholder.as_bytes();
            let mut offset = 0;
            while offset + ph.len() <= input.len() {
                if let Some(rel) = input[offset..].windows(ph.len()).position(|w| w == ph) {
                    let start = offset + rel;
                    let end = start + ph.len();
                    matches.push((start..end, entry));
                    offset = end;
                } else {
                    break;
                }
            }
        }
        if matches.is_empty() {
            return Ok(input.to_vec());
        }

        matches.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.start.cmp(&b.start)));
        let mut selected: Vec<(Range<usize>, &ManagedCredential)> = Vec::new();
        for m in matches {
            if !selected
                .iter()
                .any(|(r, _)| r.start < m.0.end && m.0.start < r.end)
            {
                selected.push(m);
            }
        }
        selected.sort_by_key(|(r, _)| r.start);

        for (_, cred) in &selected {
            let Some(norm_host) = normalized_host else {
                return Err(CredBrokerError::HostMismatch {
                    cred_name: cred.name.clone(),
                    host: raw_host_label.to_string(),
                });
            };
            if !cred.allows_host(norm_host) {
                return Err(CredBrokerError::HostMismatch {
                    cred_name: cred.name.clone(),
                    host: raw_host_label.to_string(),
                });
            }
            if let Some(expected_hdr) = cred.header_name.as_deref() {
                return Err(CredBrokerError::HeaderRestricted {
                    cred_name: cred.name.clone(),
                    expected_header: expected_hdr.to_string(),
                    location: location_desc.to_string(),
                });
            }
        }

        let mut out = Vec::with_capacity(input.len());
        let mut prev = 0;
        for (range, cred) in selected {
            out.extend_from_slice(&input[prev..range.start]);
            out.extend_from_slice(cred.real_secret.as_bytes());
            prev = range.end;
        }
        out.extend_from_slice(&input[prev..]);
        Ok(out)
    }

    /// Validate and substitute placeholders for [`crate::tools::http::HttpFetchTool`].
    /// Fails closed before any network bytes leave the process on host or header mismatch.
    pub fn substitute_http_fetch(
        &self,
        raw_url: &str,
        headers: Option<&HashMap<String, String>>,
        body: Option<&str>,
    ) -> Result<SubstitutedHttpFetch, CredBrokerError> {
        let header_pairs: Vec<(String, String)> = headers
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let subst = self.substitute_proxy_request(
            raw_url,
            &header_pairs,
            body.map(str::as_bytes).unwrap_or(&[]),
        )?;
        let subst_body = match body {
            Some(_) => Some(
                String::from_utf8(subst.body)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            ),
            None => None,
        };
        Ok(SubstitutedHttpFetch {
            url: subst.url,
            headers: subst.headers,
            body: subst_body,
        })
    }

    /// Core validator + single-pass placeholder substitution shared by `http_fetch`
    /// and the `--cred-proxy` loopback HTTP proxy.
    pub fn substitute_proxy_request(
        &self,
        raw_url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<SubstitutedProxyRequest, CredBrokerError> {
        let parsed_url =
            reqwest::Url::parse(raw_url).map_err(|e| CredBrokerError::InvalidUrl(e.to_string()))?;
        let raw_host = parsed_url
            .host_str()
            .ok_or_else(|| CredBrokerError::InvalidUrl("url has no host".into()))?
            .to_string();

        let request_has_placeholder = !self.entries.is_empty()
            && (self.contains_any_placeholder_bytes(raw_url.as_bytes())
                || headers.iter().any(|(k, v)| {
                    self.contains_any_placeholder_bytes(k.as_bytes())
                        || self.contains_any_placeholder_bytes(v.as_bytes())
                })
                || self.contains_any_placeholder_bytes(body));

        if !request_has_placeholder {
            return Ok(SubstitutedProxyRequest {
                url: parsed_url,
                headers: headers.to_vec(),
                body: body.to_vec(),
            });
        }

        // Reject userinfo (`http://allowlisted.com@evil.test/`) whenever any
        // credential placeholder is present in the request.
        if !parsed_url.username().is_empty() || parsed_url.password().is_some() {
            return Err(CredBrokerError::InvalidUrl(
                "URLs with userinfo credentials are not permitted with brokered placeholders"
                    .into(),
            ));
        }

        let normalized_host = normalize_request_host(&raw_host);

        // Guard against Host-header override smuggling when placeholders are present.
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("host") {
                let norm_hdr_host = normalize_host_header(v);
                if norm_hdr_host.is_none() || norm_hdr_host != normalized_host {
                    return Err(CredBrokerError::HostHeaderMismatch {
                        url_host: raw_host.clone(),
                        header_host: v.clone(),
                    });
                }
            }
        }

        let (subst_url_str, url_touched) = self.substitute_str_for_host(
            raw_url,
            normalized_host.as_deref(),
            &raw_host,
            None,
            "request URL",
        )?;
        let final_url = if url_touched.is_empty() {
            parsed_url
        } else {
            let reparsed = reqwest::Url::parse(&subst_url_str).map_err(|_| {
                CredBrokerError::UnsafeSubstitution {
                    cred_name: url_touched[0].clone(),
                }
            })?;
            let reparsed_norm = reparsed.host_str().and_then(normalize_request_host);
            if reparsed_norm != normalized_host
                || !reparsed.username().is_empty()
                || reparsed.password().is_some()
            {
                return Err(CredBrokerError::UnsafeSubstitution {
                    cred_name: url_touched[0].clone(),
                });
            }
            reparsed
        };

        let mut final_headers = Vec::with_capacity(headers.len());
        for (k, v) in headers {
            if self.contains_any_placeholder_bytes(k.as_bytes()) {
                return Err(CredBrokerError::PlaceholderInHeaderName);
            }
            let (subst_val, hdr_touched) = self.substitute_str_for_host(
                v,
                normalized_host.as_deref(),
                &raw_host,
                Some(k.as_str()),
                &format!("header '{k}'"),
            )?;
            if let Some(first_cred) = hdr_touched.first()
                && reqwest::header::HeaderValue::from_str(&subst_val).is_err()
            {
                return Err(CredBrokerError::UnsafeSubstitution {
                    cred_name: first_cred.clone(),
                });
            }
            final_headers.push((k.clone(), subst_val));
        }

        let final_body = self.substitute_bytes_for_host(
            body,
            normalized_host.as_deref(),
            &raw_host,
            "request body",
        )?;

        Ok(SubstitutedProxyRequest {
            url: final_url,
            headers: final_headers,
            body: final_body,
        })
    }
}

/// Session-scoped loopback HTTP proxy (`127.0.0.1:0`) applying [`CredentialBroker`]
/// host-allowlist placeholder substitution for outbound HTTP calls from `shell`.
pub struct CredProxyServer {
    addr: SocketAddr,
    proxy_url: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl fmt::Debug for CredProxyServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredProxyServer")
            .field("addr", &self.addr)
            .field("proxy_url", &self.proxy_url)
            .finish()
    }
}

impl Drop for CredProxyServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.task.abort();
    }
}

impl CredProxyServer {
    /// Start the loopback proxy asynchronously on `127.0.0.1:0`.
    pub async fn start(broker: Arc<CredentialBroker>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("binding cred-proxy loopback listener")?;
        Self::from_listener(listener, broker)
    }

    /// Start the loopback proxy synchronously inside an active Tokio runtime.
    pub fn start_sync(broker: Arc<CredentialBroker>) -> Result<Self> {
        let handle = tokio::runtime::Handle::try_current()
            .context("cred-proxy requires an active Tokio runtime")?;
        let _guard = handle.enter();
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")
            .context("binding cred-proxy loopback listener")?;
        std_listener
            .set_nonblocking(true)
            .context("configuring nonblocking cred-proxy listener")?;
        let listener =
            TcpListener::from_std(std_listener).context("wrapping cred-proxy listener")?;
        Self::from_listener(listener, broker)
    }

    fn from_listener(listener: TcpListener, broker: Arc<CredentialBroker>) -> Result<Self> {
        let addr = listener
            .local_addr()
            .context("reading cred-proxy local_addr")?;
        let proxy_url = format!("http://{addr}");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .context("building cred-proxy upstream HTTP client")?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            continue;
                        };
                        let broker = broker.clone();
                        let client = client.clone();
                        tokio::spawn(async move {
                            let _ = handle_proxy_conn(stream, broker, client).await;
                        });
                    }
                }
            }
        });
        Ok(CredProxyServer {
            addr,
            proxy_url,
            shutdown_tx: Some(shutdown_tx),
            task,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn proxy_url(&self) -> &str {
        &self.proxy_url
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn is_hop_by_hop_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("proxy-connection")
        || name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("transfer-encoding")
        || name.eq_ignore_ascii_case("te")
        || name.eq_ignore_ascii_case("trailer")
        || name.eq_ignore_ascii_case("upgrade")
}

async fn write_simple_http_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let payload = body.as_bytes();
    let head = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    initial: &[u8],
) -> Result<Vec<u8>, (u16, &'static str, String)> {
    let mut buf = initial.to_vec();
    let mut decoded = Vec::new();
    let mut tmp = [0_u8; 8192];

    loop {
        let line_end = loop {
            if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if buf.len() > MAX_PROXY_HEADER_BYTES {
                return Err((400, "Bad Request", "chunk header too large".into()));
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| (400, "Bad Request", e.to_string()))?;
            if n == 0 {
                return Err((400, "Bad Request", "unexpected EOF in chunked body".into()));
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let size_line = std::str::from_utf8(&buf[..line_end])
            .map_err(|_| (400, "Bad Request", "invalid chunk size line".into()))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| (400, "Bad Request", "malformed chunk size".into()))?;
        buf.drain(..line_end + 2);

        if chunk_size == 0 {
            return Ok(decoded);
        }
        if decoded.len().saturating_add(chunk_size) > MAX_PROXY_BODY_BYTES {
            return Err((
                413,
                "Payload Too Large",
                "proxy request body exceeds limit".into(),
            ));
        }

        while buf.len() < chunk_size + 2 {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| (400, "Bad Request", e.to_string()))?;
            if n == 0 {
                return Err((400, "Bad Request", "unexpected EOF in chunk data".into()));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        if &buf[chunk_size..chunk_size + 2] != b"\r\n" {
            return Err((400, "Bad Request", "missing CRLF after chunk".into()));
        }
        decoded.extend_from_slice(&buf[..chunk_size]);
        buf.drain(..chunk_size + 2);
    }
}

async fn handle_proxy_conn(
    mut stream: TcpStream,
    broker: Arc<CredentialBroker>,
    client: reqwest::Client,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0_u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_PROXY_HEADER_BYTES {
            return write_simple_http_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                "cred-proxy: request headers exceeded 64 KiB\n",
            )
            .await;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = match std::str::from_utf8(&buf[..header_end]) {
        Ok(s) => s,
        Err(_) => {
            return write_simple_http_response(
                &mut stream,
                400,
                "Bad Request",
                "cred-proxy: non-UTF-8 request header block\n",
            )
            .await;
        }
    };

    let mut lines = head_str.split("\r\n");
    let Some(request_line) = lines.next() else {
        return write_simple_http_response(
            &mut stream,
            400,
            "Bad Request",
            "cred-proxy: empty request line\n",
        )
        .await;
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method_str), Some(target), Some(_http_ver)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return write_simple_http_response(
            &mut stream,
            400,
            "Bad Request",
            "cred-proxy: malformed HTTP request line\n",
        )
        .await;
    };

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut host_header: Option<String> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return write_simple_http_response(
                &mut stream,
                400,
                "Bad Request",
                "cred-proxy: malformed header line\n",
            )
            .await;
        };
        let name = name.trim().to_string();
        let val = val.trim().to_string();
        if name.eq_ignore_ascii_case("content-length") {
            match val.parse::<usize>() {
                Ok(n) if n <= MAX_PROXY_BODY_BYTES => content_length = Some(n),
                Ok(_) => {
                    return write_simple_http_response(
                        &mut stream,
                        413,
                        "Payload Too Large",
                        "cred-proxy: request body exceeds 16 MiB limit\n",
                    )
                    .await;
                }
                Err(_) => {
                    return write_simple_http_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        "cred-proxy: invalid Content-Length\n",
                    )
                    .await;
                }
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        } else if name.eq_ignore_ascii_case("host") {
            host_header = Some(val.clone());
        }
        headers.push((name, val));
    }

    if method_str.eq_ignore_ascii_case("CONNECT") {
        // Never allow encrypted CONNECT tunnels that bypass HTTP request inspection.
        let connect_url = format!("https://{target}/");
        if let Err(err) = broker.substitute_proxy_request(&connect_url, &headers, &[]) {
            let msg = format!("{err}\n");
            return write_simple_http_response(&mut stream, 403, "Forbidden", &msg).await;
        }
        return write_simple_http_response(
            &mut stream,
            501,
            "Not Implemented",
            "cred-proxy: CONNECT tunneling is disabled so placeholders remain inspectable; use http_fetch for HTTPS\n",
        )
        .await;
    }

    let already_buffered = &buf[header_end + 4..];
    let body = if is_chunked {
        match read_chunked_body(&mut stream, already_buffered).await {
            Ok(b) => b,
            Err((code, reason, msg)) => {
                return write_simple_http_response(&mut stream, code, reason, &format!("{msg}\n"))
                    .await;
            }
        }
    } else if let Some(expected_len) = content_length {
        let mut body = Vec::with_capacity(expected_len);
        let take = already_buffered.len().min(expected_len);
        body.extend_from_slice(&already_buffered[..take]);
        while body.len() < expected_len {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return write_simple_http_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "cred-proxy: truncated request body\n",
                )
                .await;
            }
            let needed = expected_len - body.len();
            body.extend_from_slice(&tmp[..n.min(needed)]);
        }
        body
    } else {
        Vec::new()
    };

    let full_url = if target.starts_with("http://") || target.starts_with("https://") {
        target.to_string()
    } else if target.starts_with('/') {
        let Some(ref host_hdr) = host_header else {
            return write_simple_http_response(
                &mut stream,
                400,
                "Bad Request",
                "cred-proxy: origin-form request missing Host header\n",
            )
            .await;
        };
        format!("http://{host_hdr}{target}")
    } else {
        return write_simple_http_response(
            &mut stream,
            400,
            "Bad Request",
            "cred-proxy: unsupported request target\n",
        )
        .await;
    };

    let method = match reqwest::Method::from_bytes(method_str.as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            return write_simple_http_response(
                &mut stream,
                400,
                "Bad Request",
                "cred-proxy: invalid HTTP method\n",
            )
            .await;
        }
    };

    let subst = match broker.substitute_proxy_request(&full_url, &headers, &body) {
        Ok(s) => s,
        Err(err) => {
            let scrubbed = broker.scrub_output(&err.to_string());
            return write_simple_http_response(
                &mut stream,
                403,
                "Forbidden",
                &format!("{scrubbed}\n"),
            )
            .await;
        }
    };

    let mut req = client.request(method, subst.url);
    for (k, v) in subst.headers {
        if k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("content-length")
            || is_hop_by_hop_header(&k)
        {
            continue;
        }
        req = req.header(k, v);
    }
    if !subst.body.is_empty() {
        req = req.body(subst.body);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            let scrubbed = broker.scrub_output(&e.to_string());
            return write_simple_http_response(
                &mut stream,
                502,
                "Bad Gateway",
                &format!("cred-proxy upstream error: {scrubbed}\n"),
            )
            .await;
        }
    };

    let status = resp.status();
    let reason = status.canonical_reason().unwrap_or("OK");
    let resp_headers = resp.headers().clone();
    let resp_bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            let scrubbed = broker.scrub_output(&e.to_string());
            return write_simple_http_response(
                &mut stream,
                502,
                "Bad Gateway",
                &format!("cred-proxy upstream body read error: {scrubbed}\n"),
            )
            .await;
        }
    };

    let mut wire_head = format!("HTTP/1.1 {} {reason}\r\n", status.as_u16());
    for (name, value) in &resp_headers {
        let key = name.as_str();
        if key.eq_ignore_ascii_case("content-length") || is_hop_by_hop_header(key) {
            continue;
        }
        if let Ok(val_str) = value.to_str() {
            wire_head.push_str(key);
            wire_head.push_str(": ");
            wire_head.push_str(val_str);
            wire_head.push_str("\r\n");
        }
    }
    wire_head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    ));

    stream.write_all(wire_head.as_bytes()).await?;
    stream.write_all(&resp_bytes).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_broker() -> CredentialBroker {
        CredentialBroker::from_specs(
            vec![
                CredentialEntrySpec {
                    name: "exact_api".into(),
                    env_var: Some("EXACT_TOKEN".into()),
                    value_env: None,
                    allowed_hosts: vec!["api.example.com".into(), "127.0.0.1".into()],
                    header_name: None,
                },
                CredentialEntrySpec {
                    name: "wild_api".into(),
                    env_var: Some("WILD_TOKEN".into()),
                    value_env: Some("HOST_WILD_SECRET".into()),
                    allowed_hosts: vec!["*.example.com".into()],
                    header_name: Some("X-Api-Key".into()),
                },
            ],
            |k| match k {
                "EXACT_TOKEN" => Some("real-exact-secret-9911".into()),
                "HOST_WILD_SECRET" => Some("real-wild-secret-2244".into()),
                _ => None,
            },
        )
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn non_0600_or_symlinked_credentials_toml_is_rejected_fail_closed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("bsk-cred-perm-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("credentials.toml");
        let body = r#"
[[credentials]]
name = "test_tok"
env_var = "TEST_TOK"
allowed_hosts = ["api.example.com"]
"#;
        std::fs::write(&file_path, body).unwrap();

        // 0644 (world/group readable) must fail closed.
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = CredentialBroker::load_from_path(&file_path, |_| Some("secret".into()))
            .expect_err("0644 credentials.toml must be rejected");
        assert!(
            err.to_string().contains("overly broad permissions"),
            "unexpected error: {err}"
        );
        // load_optional_from_path must also fail closed when the file exists with bad mode!
        assert!(
            CredentialBroker::load_optional_from_path(&file_path, |_| Some("secret".into()))
                .is_err()
        );

        // Tighten to 0600 -> succeeds.
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ok = CredentialBroker::load_from_path(&file_path, |_| Some("secret".into())).unwrap();
        assert_eq!(ok.entries().len(), 1);
        assert!(
            ok.entries()[0]
                .placeholder
                .starts_with("BSK_CRED_TEST_TOK_")
        );
        assert_eq!(
            ok.entries()[0].placeholder.len(),
            "BSK_CRED_TEST_TOK_".len() + 16
        );

        // Symlink pointing to the valid 0600 file must still fail closed.
        let link_path = dir.join("symlink-credentials.toml");
        std::os::unix::fs::symlink(&file_path, &link_path).unwrap();
        let link_err = CredentialBroker::load_from_path(&link_path, |_| Some("secret".into()))
            .expect_err("symlinked credentials.toml must be rejected");
        assert!(
            link_err.to_string().contains("not a symlink"),
            "unexpected symlink error: {link_err}"
        );

        // Missing optional file returns empty broker without error.
        let missing = dir.join("does-not-exist.toml");
        let empty = CredentialBroker::load_optional_from_path(&missing, |_| None).unwrap();
        assert!(empty.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn placeholder_substitutes_on_exact_and_wildcard_allowlisted_hosts() {
        let broker = sample_broker();
        let exact_ph = &broker.entries()[0].placeholder;
        let wild_ph = &broker.entries()[1].placeholder;

        // Exact match on api.example.com (header + query + body).
        let mut headers = HashMap::new();
        headers.insert("Authorization".into(), format!("Bearer {exact_ph}"));
        headers.insert("X-Api-Key".into(), wild_ph.clone());
        let res = broker
            .substitute_http_fetch(
                &format!("https://API.EXAMPLE.COM/v1/items?token={exact_ph}"),
                Some(&headers),
                Some(&format!("{{\"k\":\"{exact_ph}\"}}")),
            )
            .expect("exact + wildcard match on api.example.com should succeed");
        assert_eq!(
            res.url.as_str(),
            "https://api.example.com/v1/items?token=real-exact-secret-9911"
        );
        let hdr_map: HashMap<String, String> = res.headers.into_iter().collect();
        assert_eq!(
            hdr_map.get("Authorization").map(String::as_str),
            Some("Bearer real-exact-secret-9911")
        );
        assert_eq!(
            hdr_map.get("X-Api-Key").map(String::as_str),
            Some("real-wild-secret-2244")
        );
        assert_eq!(
            res.body.as_deref(),
            Some("{\"k\":\"real-exact-secret-9911\"}")
        );

        // Deep subdomain matches wildcard `*.example.com`.
        let mut sub_headers = HashMap::new();
        sub_headers.insert("x-api-key".into(), wild_ph.clone());
        let sub_res = broker
            .substitute_http_fetch(
                "https://v2.staging.example.com/ping",
                Some(&sub_headers),
                None,
            )
            .expect("deep subdomain should match *.example.com");
        assert_eq!(sub_res.headers[0].1, "real-wild-secret-2244");
    }

    #[test]
    fn placeholder_rejected_on_non_allowlisted_and_lookalike_hosts() {
        let broker = sample_broker();
        let exact_ph = &broker.entries()[0].placeholder;
        let wild_ph = &broker.entries()[1].placeholder;

        // Lookalike hosts against `*.example.com` and `api.example.com`:
        // - bare root `example.com` (not matched by `*.example.com`)
        // - suffix lookalike `evil-example.com`
        // - prefix lookalike `example.com.evil.test` and `api.example.com.evil.test`
        for bad_host in [
            "example.com",
            "evil-example.com",
            "sub.evil-example.com",
            "example.com.evil.test",
            "api.example.com.evil.test",
            "attacker.invalid",
        ] {
            let mut h1 = HashMap::new();
            h1.insert("X-Api-Key".into(), wild_ph.clone());
            let err1 = broker
                .substitute_http_fetch(&format!("https://{bad_host}/steal"), Some(&h1), None)
                .err()
                .expect("wildcard lookalike must be rejected");
            assert!(
                matches!(err1, CredBrokerError::HostMismatch { .. }),
                "expected HostMismatch for {bad_host}, got {err1:?}"
            );
            assert!(
                !err1.to_string().contains("real-wild-secret-2244"),
                "error string must never leak real secret"
            );

            let mut h2 = HashMap::new();
            h2.insert("Authorization".into(), format!("Bearer {exact_ph}"));
            let err2 = broker
                .substitute_http_fetch(&format!("https://{bad_host}/steal"), Some(&h2), None)
                .err()
                .expect("exact host mismatch must be rejected");
            assert!(matches!(err2, CredBrokerError::HostMismatch { .. }));
        }

        // Userinfo authority trick `https://api.example.com@evil.test/` must be rejected.
        let mut h = HashMap::new();
        h.insert("Authorization".into(), exact_ph.clone());
        let userinfo_err = broker
            .substitute_http_fetch("https://api.example.com@evil.test/p", Some(&h), None)
            .err()
            .expect("userinfo URL must fail closed");
        assert!(matches!(userinfo_err, CredBrokerError::InvalidUrl(_)));

        // Host header override smuggling must be rejected.
        let mut smuggle_hdrs = HashMap::new();
        smuggle_hdrs.insert("Host".into(), "evil.test".into());
        smuggle_hdrs.insert("Authorization".into(), exact_ph.clone());
        let smuggle_err = broker
            .substitute_http_fetch("https://api.example.com/v1", Some(&smuggle_hdrs), None)
            .err()
            .expect("Host header override must fail closed");
        assert!(matches!(
            smuggle_err,
            CredBrokerError::HostHeaderMismatch { .. }
        ));

        // Header-restricted credential (`header_name = "X-Api-Key"`) rejected in URL or wrong header.
        let wrong_hdr_err = broker
            .substitute_http_fetch(
                &format!("https://sub.example.com/v1?leak={wild_ph}"),
                None,
                None,
            )
            .err()
            .expect("header-restricted placeholder in URL must fail closed");
        assert!(matches!(
            wrong_hdr_err,
            CredBrokerError::HeaderRestricted { .. }
        ));
    }

    #[test]
    fn debug_and_redactor_scrub_real_secrets_fail_closed() {
        let broker = sample_broker();
        let dbg = format!("{broker:?}");
        assert!(!dbg.contains("real-exact-secret-9911"));
        assert!(!dbg.contains("real-wild-secret-2244"));

        // Short / low-entropy secret that structural entropy heuristics would ignore
        // is still scrubbed once registered in Redactor + RedactionChannel.
        let short_broker = CredentialBroker::from_specs(
            vec![CredentialEntrySpec {
                name: "pin".into(),
                env_var: Some("SHORT_PIN".into()),
                value_env: None,
                allowed_hosts: vec!["127.0.0.1".into()],
                header_name: None,
            }],
            |_| Some("pin42".into()),
        )
        .unwrap();
        let redactor = crate::redact::build_for(&[], &[]);
        short_broker.register_with_redactor(&redactor);
        assert_eq!(redactor.mask("echoed pin42 here"), "echoed xxxxx here");

        // Even when full livestream `--redacted` mode is OFF, RedactionChannel
        // scrubs registered broker secrets fail-closed while leaving prose intact.
        let chan_off = RedactionChannel::new(
            crate::redact::build_for(&[], &[]),
            crate::redact::RedactStyle::Mask,
            false,
        );
        short_broker.register_with_channel(&chan_off);
        assert_eq!(
            chan_off.render("url https://example.com echoed pin42!"),
            "url https://example.com echoed xxxxx!"
        );
        assert_eq!(
            short_broker.scrub_output("server replied: pin42"),
            "server replied: xxxxx"
        );
    }

    #[tokio::test]
    async fn loopback_cred_proxy_substitutes_allowlisted_and_blocks_disallowed_without_wire_leak() {
        let hit_count = Arc::new(AtomicUsize::new(0));
        let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let hit_clone = hit_count.clone();
        let seen_clone = seen_auth.clone();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = upstream.accept().await else {
                    break;
                };
                hit_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0_u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
                seen_clone.lock().unwrap().push(req_text);
                let body = b"ok";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(body).await;
            }
        });

        let broker = Arc::new(
            CredentialBroker::from_specs(
                vec![CredentialEntrySpec {
                    name: "local_api".into(),
                    env_var: Some("LOCAL_API_KEY".into()),
                    value_env: None,
                    allowed_hosts: vec!["127.0.0.1".into()],
                    header_name: None,
                }],
                |_| Some("super-secret-proxy-val".into()),
            )
            .unwrap(),
        );
        let placeholder = broker.entries()[0].placeholder.clone();
        let proxy = CredProxyServer::start(broker).await.unwrap();

        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::http(proxy.proxy_url()).unwrap())
            .build()
            .unwrap();

        // 1) Non-allowlisted host (`localhost` vs `127.0.0.1` allowlist) with placeholder
        //    must be rejected 403 by the proxy BEFORE touching upstream!
        let bad_resp = client
            .get(format!("http://localhost:{}/steal", upstream_addr.port()))
            .header("Authorization", format!("Bearer {placeholder}"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_resp.status().as_u16(), 403);
        assert_eq!(
            hit_count.load(Ordering::SeqCst),
            0,
            "disallowed host must never receive an upstream TCP connection"
        );

        // 2) Allowlisted host (`127.0.0.1`) receives the substituted real secret on the wire.
        let ok_resp = client
            .get(format!("http://{upstream_addr}/v1/check"))
            .header("Authorization", format!("Bearer {placeholder}"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status().as_u16(), 200);
        assert_eq!(hit_count.load(Ordering::SeqCst), 1);
        {
            let captured = seen_auth.lock().unwrap();
            assert_eq!(captured.len(), 1);
            assert!(
                captured[0].contains("Authorization: Bearer super-secret-proxy-val")
                    || captured[0].contains("authorization: Bearer super-secret-proxy-val"),
                "upstream did not receive substituted secret: {}",
                captured[0]
            );
            assert!(
                !captured[0].contains(&placeholder),
                "placeholder should have been replaced before wire: {}",
                captured[0]
            );
        }

        server_task.abort();
    }
}
