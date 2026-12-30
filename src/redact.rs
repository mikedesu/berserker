//! Fail-closed redaction for the stream-safe output surface (Phase 4).
//!
//! Detects, in every string bound for a display/stream/export sink, the
//! structural patterns (URL, email, JWT, known API-key shapes, high-entropy
//! secrets, IPv4/IPv6, hostname), the **program-name seed** alternation (derived
//! from the engagement scope), and an optional operator word list that tolerates
//! case/leet/separator mangling.
//!
//! This is an **output** guard only. The model and the local session store
//! always see full fidelity (see the Phase 4 invariant in `ROADMAP.md`);
//! redaction runs at the display / stream / export boundary. Fail-closed: when a
//! classifier is unsure it redacts.
//!
//! Two render styles (Slice 4b):
//! - [`RedactStyle::Mask`] — equal-length [`REDACT_GLYPH`] runs; preserves column
//!   widths, so a token clipped at a pane edge can never leak (callers redact
//!   **before** any width-truncation). The conservative default.
//! - [`RedactStyle::Pseudonym`] — entity-consistent labels (`HOST-1`, `IP-2`) so
//!   a redacted stream stays *followable*; stable within a run.
//!
//! [`RedactionChannel`] is the single chokepoint every sink routes through; its
//! [`RedactionState`] is **sticky one-way** — once activated it cannot be turned
//! off until exit (pinned by a test). The structural detectors are a clean-room
//! port of agent-bbs's proven `bbs-dashboard` redactor (URL/email/IPv4/IPv6/host,
//! plus the seed alternation and the mangle-tolerant word list); the JWT and
//! API-key and high-entropy secret detectors, the pseudonyms, and the sticky
//! channel are all new here.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use regex::{Captures, Regex};

/// One-per-char mask. Equal length preserves column widths (mask-before-truncate).
/// `x`, not `*`: asterisk runs read as markdown emphasis to a human and get mangled
/// if redacted output is ever rendered as markdown (a redacted sink may be copied /
/// logged); `x` is unambiguous. Phase 6 makes this theme-configurable
/// (`redacted_glyph`). Must stay a single character (callers assume one glyph/char).
pub const REDACT_GLYPH: &str = "x";

const MIN_SEED_TOKEN: usize = 3; // shortest program sub-token used as a redaction seed
const MIN_WORD_LEN: usize = 2; // shortest custom word accepted (avoids masking everything)
const SCOPE_SEED_MIN_LABEL: usize = 4; // shortest scope label auto-seeded (skips api/com/www/dev)
const OPERATOR_MIN_PHRASE: usize = 6; // shortest operator-input line masked as a verbatim phrase

const SECRET_MIN_LEN: usize = 20; // shortest run considered a possible secret
const SECRET_MIN_ENTROPY: f64 = 3.0; // bits/char; english prose ~2.5–3, random base64/hex higher

// Structural (seed-independent) patterns — always on in redacted mode. Each masks
// its whole match; the order matters (URL/email/JWT/key before the broad host and
// IP rules, so a composite token masks as one unit).

// URL: any `scheme://…` run up to whitespace (covers host + port + path + query).
const URL_PATTERN: &str = r"(?i)\b[a-z][a-z0-9+.\-]*://\S+";
// Email: run before the hostname pass so the whole `local@domain.tld` masks as one.
const EMAIL_PATTERN: &str = r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,}\b";
// JWT: three base64url segments; the `eyJ` head is base64url of `{"` — a strong,
// low-false-positive signal. Masked whole, ahead of the host/secret passes.
const JWT_PATTERN: &str = r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\b";
// Known API-key shapes — masked regardless of entropy (verbose mode for comments).
const KEY_PATTERN: &str = r"(?x)
    \b(?:
        AKIA[0-9A-Z]{16}               # AWS access key id
      | gh[pousr]_[A-Za-z0-9]{20,}     # GitHub personal/oauth/user/server/refresh tokens
      | xox[baprs]-[A-Za-z0-9-]{10,}   # Slack tokens
      | sk-[A-Za-z0-9]{20,}            # OpenAI/DeepSeek-style secret keys
      | AIza[0-9A-Za-z_-]{20,}         # Google API key
    )";
// IPv4: four dotted 1–3 digit octets (broad; a 4-part version string masks too).
const IPV4_PATTERN: &str = r"\b\d{1,3}(?:\.\d{1,3}){3}\b";
// IPv6: the full 8-group form, OR any `::`-compressed form, with its immediate
// non-hex-letter neighbors captured (groups 1 and 3) so `Error::Exec`,
// `std::collections`, `foo::bar` and the like — where the `::` abuts an ordinary
// (non-hex) identifier letter — are rejected in the closure, which also validates
// the candidate as a real address via `std::net::Ipv6Addr`. The neighbor class is
// deliberately `[g-zG-Z_]` only: hex letters (a–f) and digits belong to the
// address, so a maximal run never leaves one stranded as a neighbor.
const IPV6_PATTERN: &str = r"([g-zG-Z_]?)((?:[0-9a-fA-F]{1,4}:){7}[0-9a-fA-F]{1,4}|(?:[0-9a-fA-F]{1,4}(?::[0-9a-fA-F]{1,4})*)?::(?:[0-9a-fA-F]{1,4}(?::[0-9a-fA-F]{1,4})*)?)([g-zG-Z_]?)";
// Hostname: one-or-more DNS labels then a 2+ letter TLD (so multi-label TLDs like
// `.co.jp` fall out naturally), plus any attached `:port` and `/path`. Deliberately
// broad — in a live-stream guard, over-redaction beats a leak — but the closure
// spares tokens whose final label is a code/config/doc extension (`main.rs`,
// `Cargo.toml`, `README.md`), which are chatter about the harness, not targets.
const HOST_PATTERN: &str =
    r"(?i)\b(?:[a-z0-9](?:[a-z0-9\-]{0,61}[a-z0-9])?\.)+[a-z]{2,}(?::\d+)?(?:/\S*)?";
// Final labels that mark a filename, not a hostname, so the host pass leaves them
// be. `rs`/`md` are also real ccTLDs — included deliberately (the operator asked
// for readable code references); an in-scope program is still masked by its seed,
// and `--redact-words` force-masks anything this spares. Tunable.
const CODE_EXTENSIONS: &[&str] = &[
    "rs", "toml", "lock", "json", "yaml", "yml", "md", "txt", "log", "cfg", "ini", "conf", "py",
    "js", "ts", "go", "rb", "cpp", "hpp", "rlib", "rmeta",
];
// High-entropy candidate: a long run of secret-ish chars. Whether it is actually
// masked is decided by [`looks_secret`] in the replacement closure.
const SECRET_PATTERN: &str = r"[A-Za-z0-9+/_=-]{20,}";

// Absolute directory path (`/etc`, `/mnt/tmp`, `/usr/local/bin`). Group 1 is the char
// before the leading slash (start-of-string or a non-word char), re-emitted so the path's
// slash must begin at a boundary — `and/or`, `TCP/IP`, `read/write` (a slash after a word
// char) are left alone. Group 2 is the path itself (one or more `/segment`), masked whole.
const PATH_PATTERN: &str = r"(^|[^\w])(/[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)*)";

// Filename-shaped token: a name plus one or more dotted parts (`main.rs`, `report.pdf`,
// `app.min.js`). A broad shape; [`looks_like_filename`] in the closure rejects prose
// abbreviations (`e.g`, `i.e`) and version numbers (`1.2.3`). Under `--redacted` this masks
// filenames the host pass deliberately spares (livestream safety; operator request).
const FILE_PATTERN: &str = r"[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)+";

// Mangle tolerance between characters of a custom word: zero-or-more of the common
// obfuscation separators (whitespace, dot, underscore, hyphen).
const MANGLE_SEP: &str = r"[\s._-]*";

/// The kind of entity a detector pass matched — carried so the pseudonym style
/// can label by type (`HOST-1`, `IP-2`, …).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Url,
    Email,
    Jwt,
    Key,
    Ipv4,
    Ipv6,
    Host,
    Secret,
    Program,
    /// An absolute directory path (`/etc`, `/mnt/tmp`).
    Path,
    /// A filename-shaped token (`main.rs`, `report.pdf`).
    File,
    /// A verbatim run of the operator's own submitted input (see [`OperatorTerms`]).
    Operator,
}

impl Kind {
    /// Pseudonym label prefix. IPv4 and IPv6 share `IP` (one address space to a
    /// viewer), so their counters must be pooled by this prefix, not by `Kind`.
    fn prefix(self) -> &'static str {
        match self {
            Kind::Url => "URL",
            Kind::Email => "EMAIL",
            Kind::Jwt => "JWT",
            Kind::Key => "KEY",
            Kind::Ipv4 | Kind::Ipv6 => "IP",
            Kind::Host => "HOST",
            Kind::Secret => "SECRET",
            Kind::Program => "NAME",
            Kind::Path => "PATH",
            Kind::File => "FILE",
            Kind::Operator => "INPUT",
        }
    }
}

/// Whether a candidate parses as a real IPv6 address — the final gate on the
/// `::`-compressed form, which is otherwise shape-permissive.
fn is_ipv6(s: &str) -> bool {
    s.parse::<std::net::Ipv6Addr>().is_ok()
}

/// Whether a host-pattern match is really a filename (its final label is a known
/// code/config/doc extension), in which case the host pass leaves it unmasked.
fn is_code_file(host_match: &str) -> bool {
    // Trim any `:port` / `/path` to isolate the host, then take its last label.
    let host = host_match.split(['/', ':']).next().unwrap_or(host_match);
    match host.rsplit('.').next() {
        Some(ext) => CODE_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext)),
        None => false,
    }
}

/// Whether a [`FILE_PATTERN`] match really looks like a filename, as opposed to a prose
/// abbreviation (`e.g`, `i.e`) or a version number (`1.2.3`). The final extension must be
/// 1–10 chars and contain a letter; and a `X.Y` where both the base and the extension are a
/// single char is rejected (so `e.g`/`i.e`/`U.S` survive while `a.py`/`main.rs` do not).
fn looks_like_filename(m: &str) -> bool {
    let Some((base, ext)) = m.rsplit_once('.') else {
        return false;
    };
    let ext_len = ext.chars().count();
    if !(1..=10).contains(&ext_len) || !ext.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    let base_short = base.chars().filter(|c| *c != '.').count() <= 1;
    !(base_short && ext_len <= 1)
}

/// How a detected span is rewritten. [`Redactor::apply`] walks the detector
/// passes and asks the policy for each match's replacement, so the equal-length
/// mask and the entity-consistent pseudonymizer share one detection engine.
trait Replace {
    fn replace(&mut self, kind: Kind, matched: &str) -> String;
}

/// Equal-length masking with the redactor's glyph — layout-preserving.
struct MaskReplace<'a> {
    glyph: &'a str,
}
impl Replace for MaskReplace<'_> {
    fn replace(&mut self, _kind: Kind, matched: &str) -> String {
        self.glyph.repeat(matched.chars().count())
    }
}

/// Entity-consistent pseudonyms (`HOST-1`, `IP-2`). Stable within a run: the same
/// normalized entity always maps to the same label, and labels are numbered per
/// prefix in first-seen order. State, so it lives behind the channel's mutex.
#[derive(Default)]
struct Pseudonymizer {
    table: HashMap<(&'static str, String), String>,
    counts: HashMap<&'static str, u32>,
}

impl Replace for Pseudonymizer {
    fn replace(&mut self, kind: Kind, matched: &str) -> String {
        let prefix = kind.prefix();
        let key = (prefix, normalize_entity(kind, matched));
        if let Some(label) = self.table.get(&key) {
            return label.clone();
        }
        let n = self.counts.entry(prefix).or_insert(0);
        *n += 1;
        let label = format!("{prefix}-{n}");
        self.table.insert(key, label.clone());
        label
    }
}

/// Canonicalize a matched entity so trivially-different spans collapse to one
/// label: hosts drop any `:port`/`/path` (so `acme.com`, `acme.com:443`, and
/// `acme.com/login` share `HOST-1`); everything else is lowercased + trimmed.
fn normalize_entity(kind: Kind, matched: &str) -> String {
    let s = matched.trim();
    match kind {
        Kind::Host => {
            let s = s.split('/').next().unwrap_or(s);
            let s = s.split(':').next().unwrap_or(s);
            s.to_ascii_lowercase()
        }
        _ => s.to_ascii_lowercase(),
    }
}

/// Shannon entropy in bits per character — low for repetitive or natural-language
/// text, high for random tokens.
fn shannon_entropy(s: &str) -> f64 {
    let mut counts: std::collections::HashMap<char, u64> = std::collections::HashMap::new();
    let mut n: u64 = 0;
    for c in s.chars() {
        *counts.entry(c).or_insert(0) += 1;
        n += 1;
    }
    if n == 0 {
        return 0.0;
    }
    let n = n as f64;
    counts
        .values()
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// Does a long secret-charset run look like an actual secret? Length + a
/// mixedness gate (a digit, mixed case, or a base64 special char — so an ordinary
/// all-lowercase word is spared) + a Shannon-entropy floor. Fail-closed by
/// design: the gate errs toward masking long random-looking tokens.
fn looks_secret(tok: &str) -> bool {
    if tok.chars().count() < SECRET_MIN_LEN {
        return false;
    }
    let has_digit = tok.chars().any(|c| c.is_ascii_digit());
    let has_upper = tok.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = tok.chars().any(|c| c.is_ascii_lowercase());
    let has_special = tok
        .chars()
        .any(|c| matches!(c, '+' | '/' | '=' | '_' | '-'));
    let mixed = has_digit || (has_upper && has_lower) || has_special;
    mixed && shannon_entropy(tok) >= SECRET_MIN_ENTROPY
}

/// Verbatim phrases from the operator's own submitted input, accumulated at
/// runtime (see [`Redactor::add_operator_input`]). The entity detectors catch the
/// *structural* sensitive tokens (hosts/IPs/keys) and scope program names in agent
/// output, but a reasoning model routinely **quotes the operator's prompt back** in
/// its `[thinking]`/answer — and ordinary prose the operator typed is not an
/// entity, so it would leak. Masking each submitted line as a case-insensitive
/// substring pattern closes that: a quoted prompt (verbatim, or embedded in a
/// larger sentence) is masked, while the model's genuine paraphrase stays readable
/// (entities within it still masked). For specific terms the operator wants masked
/// regardless of phrasing, `--redact-words` is the precise tool. Behind a mutex so
/// the shared channel can extend it per turn.
#[derive(Default)]
struct OperatorTerms {
    phrases: Vec<String>,
    regex: Option<Regex>,
}

/// Exact literal managed secrets registered by [`crate::cred_broker::CredentialBroker`].
/// Always scrubbed fail-closed regardless of length/entropy, and scrubbed by
/// [`RedactionChannel::render`] even when livestream `--redacted` mode is off.
#[derive(Default)]
struct ManagedSecrets {
    secrets: Vec<String>,
    regex: Option<Regex>,
}

/// Compiled matchers for redacted mode. The simple whole-match detectors
/// (`passes`: URL, email, JWT, key, IPv4) carry their [`Kind`]; `ipv6` and `host`
/// get validated closures (neighbor/identifier rejection, code-file sparing);
/// `secret` is entropy-gated; `seeds` is the program-name alternation (absent
/// until a program is in scope); `extra` is the operator word-list mangle
/// alternation (absent unless a list was supplied); `operator` is the per-run set
/// of the operator's own input lines (absent until input arrives). Applied in
/// order, each handing matches to a [`Replace`] policy.
pub struct Redactor {
    passes: Vec<(Kind, Regex)>,
    ipv6: Regex,
    path: Regex,
    host: Regex,
    file: Regex,
    secret: Regex,
    seeds: Option<Regex>,
    extra: Option<Regex>,
    operator: Mutex<OperatorTerms>,
    managed_secrets: Mutex<ManagedSecrets>,
    /// The mask glyph repeated per char (default [`REDACT_GLYPH`] = `x`; themeable via
    /// `[theme].redacted_glyph`). One char; set by [`Redactor::with_glyph`].
    glyph: String,
}

impl Redactor {
    /// Mask every detected token in `s` with an equal-length run of the mask glyph,
    /// preserving the string's char length.
    pub fn mask(&self, s: &str) -> String {
        self.apply(s, &mut MaskReplace { glyph: &self.glyph })
    }

    /// Set the mask glyph (the 4d `x` seam; `[theme].redacted_glyph`). Only the first
    /// char is kept (masking assumes one glyph per char); an empty string is ignored.
    pub fn with_glyph(mut self, glyph: &str) -> Self {
        if let Some(c) = glyph.chars().next() {
            self.glyph = c.to_string();
        }
        self
    }

    /// Register the operator's own submitted input so each of its lines is masked
    /// wherever it recurs in agent output (a reasoning model quoting the prompt
    /// back — see [`OperatorTerms`]). Lines shorter than [`OPERATOR_MIN_PHRASE`] are
    /// ignored (too short to be a safe substring). Idempotent per line; rebuilds the
    /// phrase regex only when a new line is added.
    pub fn add_operator_input(&self, text: &str) {
        let mut ot = self.operator.lock().expect("operator terms mutex poisoned");
        let mut changed = false;
        for line in text.lines() {
            let line = line.trim();
            if line.chars().count() < OPERATOR_MIN_PHRASE {
                continue;
            }
            if !ot.phrases.iter().any(|p| p == line) {
                ot.phrases.push(line.to_string());
                changed = true;
            }
        }
        if changed {
            ot.regex = build_operator_regex(&ot.phrases);
        }
    }

    /// Register exact secret values managed by the credential broker so any
    /// echoed secret in tool responses or terminal output is scrubbed fail-closed
    /// regardless of length or entropy.
    pub fn register_secrets<I, S>(&self, secrets: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut ms = self
            .managed_secrets
            .lock()
            .expect("managed secrets mutex poisoned");
        let mut changed = false;
        for secret in secrets {
            let s = secret.as_ref();
            if s.is_empty() {
                continue;
            }
            if !ms.secrets.iter().any(|existing| existing == s) {
                ms.secrets.push(s.to_string());
                changed = true;
            }
        }
        if changed {
            ms.regex = build_managed_secrets_regex(&ms.secrets);
        }
    }

    /// Mask only registered managed secrets (used when livestream `--redacted`
    /// mode is off so brokered credentials still never leak to terminal output).
    pub fn mask_managed_secrets(&self, s: &str) -> String {
        if let Ok(ms) = self.managed_secrets.lock()
            && let Some(re) = &ms.regex
        {
            let mut rep = MaskReplace { glyph: &self.glyph };
            return re
                .replace_all(s, |c: &Captures| rep.replace(Kind::Secret, &c[0]))
                .into_owned();
        }
        s.to_string()
    }

    /// Walk the detector passes in order, rewriting each match through `rep`.
    fn apply(&self, s: &str, rep: &mut dyn Replace) -> String {
        let mut out = s.to_string();
        if let Ok(ms) = self.managed_secrets.lock()
            && let Some(re) = &ms.regex
        {
            out = re
                .replace_all(&out, |c: &Captures| rep.replace(Kind::Secret, &c[0]))
                .into_owned();
        }
        // Operator-input phrases first: mask a quoted prompt as one block *before*
        // the entity passes break it up. If a host inside a quote were masked first,
        // the surrounding prose the operator typed would stay exposed.
        if let Ok(ot) = self.operator.lock()
            && let Some(re) = &ot.regex
        {
            out = re
                .replace_all(&out, |c: &Captures| rep.replace(Kind::Operator, &c[0]))
                .into_owned();
        }
        for (kind, re) in &self.passes {
            let kind = *kind;
            out = re
                .replace_all(&out, |c: &Captures| rep.replace(kind, &c[0]))
                .into_owned();
        }
        // Absolute directory paths (`/etc`, `/mnt/tmp`): mask the whole path, preserving
        // the char before its leading slash (so a slash after a word char — `and/or`,
        // `TCP/IP` — is left alone). Runs after URLs so a URL's own path is not re-grabbed.
        out = self
            .path
            .replace_all(&out, |c: &Captures| {
                format!("{}{}", &c[1], rep.replace(Kind::Path, &c[2]))
            })
            .into_owned();
        // IPv6: reject identifier context (captured neighbors) and non-addresses;
        // preserve the neighbor chars, redact only the validated address.
        out = self
            .ipv6
            .replace_all(&out, |c: &Captures| {
                let before = &c[1];
                let addr = &c[2];
                let after = &c[3];
                if before.is_empty() && after.is_empty() && is_ipv6(addr) {
                    rep.replace(Kind::Ipv6, addr)
                } else {
                    c[0].to_string()
                }
            })
            .into_owned();
        // Host: spare code/config/doc filenames (`main.rs`, `Cargo.toml`).
        out = self
            .host
            .replace_all(&out, |c: &Captures| {
                let m = &c[0];
                if is_code_file(m) {
                    m.to_string()
                } else {
                    rep.replace(Kind::Host, m)
                }
            })
            .into_owned();
        // Filenames (`<name>.<ext>`): mask anything filename-shaped — including the
        // code/config files the host pass deliberately spared (livestream safety; operator
        // request). `looks_like_filename` lets prose abbreviations + version numbers through.
        out = self
            .file
            .replace_all(&out, |c: &Captures| {
                let m = &c[0];
                if looks_like_filename(m) {
                    rep.replace(Kind::File, m)
                } else {
                    m.to_string()
                }
            })
            .into_owned();
        // Secret: entropy-gated long runs.
        out = self
            .secret
            .replace_all(&out, |c: &Captures| {
                let tok = &c[0];
                if looks_secret(tok) {
                    rep.replace(Kind::Secret, tok)
                } else {
                    tok.to_string()
                }
            })
            .into_owned();
        for re in [self.seeds.as_ref(), self.extra.as_ref()]
            .into_iter()
            .flatten()
        {
            out = re
                .replace_all(&out, |c: &Captures| rep.replace(Kind::Program, &c[0]))
                .into_owned();
        }
        out
    }
}

/// Program-name alternation: each seed contributes the full name plus every
/// alphanumeric sub-token of length >= [`MIN_SEED_TOKEN`], escaped and joined
/// case-insensitively (longest-first, defensive).
fn build_seed_regex(seeds: &BTreeSet<String>) -> Option<Regex> {
    let mut toks: Vec<String> = Vec::new();
    for seed in seeds {
        let s = seed.trim();
        if s.is_empty() {
            continue;
        }
        toks.push(s.to_string()); // the full program name, always
        for part in s.split(|c: char| !c.is_alphanumeric()) {
            if part.chars().count() >= MIN_SEED_TOKEN {
                toks.push(part.to_string());
            }
        }
    }
    if toks.is_empty() {
        return None;
    }
    toks.sort_by(|a, b| {
        b.chars()
            .count()
            .cmp(&a.chars().count())
            .then_with(|| a.cmp(b))
    });
    toks.dedup();
    let pattern = format!(
        "(?i)({})",
        toks.iter()
            .map(|t| regex::escape(t))
            .collect::<Vec<_>>()
            .join("|")
    );
    Regex::new(&pattern).ok()
}

/// Case-insensitive alternation of the operator's input lines as **literal
/// substrings** (each escaped; longest-first so a longer quote wins over a shorter
/// one it contains). `None` when empty. Substring (not word-bounded) so a prompt
/// quoted inside a larger model sentence still matches; the [`OPERATOR_MIN_PHRASE`]
/// floor in [`Redactor::add_operator_input`] keeps a too-short line from matching
/// fragments of unrelated words.
fn build_operator_regex(phrases: &[String]) -> Option<Regex> {
    if phrases.is_empty() {
        return None;
    }
    let mut ps: Vec<&String> = phrases.iter().collect();
    ps.sort_by(|a, b| {
        b.chars()
            .count()
            .cmp(&a.chars().count())
            .then_with(|| a.cmp(b))
    });
    let pattern = format!(
        "(?i)({})",
        ps.iter()
            .map(|p| regex::escape(p))
            .collect::<Vec<_>>()
            .join("|")
    );
    Regex::new(&pattern).ok()
}

/// Exact-literal alternation of managed broker secrets (longest-first).
fn build_managed_secrets_regex(secrets: &[String]) -> Option<Regex> {
    if secrets.is_empty() {
        return None;
    }
    let mut ordered: Vec<&String> = secrets.iter().collect();
    ordered.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let pattern = format!(
        "({})",
        ordered
            .iter()
            .map(|s| regex::escape(s))
            .collect::<Vec<_>>()
            .join("|")
    );
    Regex::new(&pattern).ok()
}

/// Leet / homoglyph expansions for a lowercase letter (the letter itself is added
/// by the caller; case is handled by the `(?i)` flag on the whole pattern).
fn leet_extra(c: char) -> &'static str {
    match c {
        'a' => "4@",
        'b' => "8",
        'e' => "3",
        'g' => "69",
        'i' => "1!|",
        'l' => "1|",
        'o' => "0",
        's' => "5$",
        't' => "7+",
        'z' => "2",
        _ => "",
    }
}

/// Mangle-tolerant sub-pattern for one custom word: drop whitespace and separator
/// characters (they become tolerance), then map each remaining char to a class of
/// itself + its leet forms, joined by optional separator runs. `None` if the word
/// has fewer than [`MIN_WORD_LEN`] meaningful characters.
fn mangle_pattern(word: &str) -> Option<String> {
    let core: Vec<char> = word
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '.' | '_' | '-'))
        .collect();
    if core.len() < MIN_WORD_LEN {
        return None;
    }
    let parts: Vec<String> = core
        .iter()
        .map(|&c| {
            let lc = c.to_ascii_lowercase();
            let extra = leet_extra(lc);
            if extra.is_empty() {
                regex::escape(&lc.to_string())
            } else {
                format!("[{}{}]", regex::escape(&lc.to_string()), extra)
            }
        })
        .collect();
    Some(parts.join(MANGLE_SEP))
}

/// Custom word-list alternation: each word's mangle pattern, joined case-insensitively.
fn build_extra_regex(words: &[String]) -> Option<Regex> {
    let mut pats: Vec<String> = words.iter().filter_map(|w| mangle_pattern(w)).collect();
    if pats.is_empty() {
        return None;
    }
    pats.sort_by_key(|p| std::cmp::Reverse(p.len())); // longest-first, defensive
    pats.dedup();
    let pattern = format!("(?i)(?:{})", pats.join("|"));
    Regex::new(&pattern).ok()
}

/// Build a redactor from explicit program-name seeds and an operator word list.
/// The structural detectors are always compiled; `seeds`/`extra` are optional.
pub fn build(seeds: &BTreeSet<String>, extra_words: &[String]) -> Redactor {
    let passes = [
        (Kind::Url, URL_PATTERN),
        (Kind::Email, EMAIL_PATTERN),
        (Kind::Jwt, JWT_PATTERN),
        (Kind::Key, KEY_PATTERN),
        (Kind::Ipv4, IPV4_PATTERN),
    ]
    .iter()
    .map(|(k, p)| {
        (
            *k,
            Regex::new(p).expect("static structural pattern is valid"),
        )
    })
    .collect();
    Redactor {
        passes,
        ipv6: Regex::new(IPV6_PATTERN).expect("static IPv6 pattern is valid"),
        path: Regex::new(PATH_PATTERN).expect("static path pattern is valid"),
        host: Regex::new(HOST_PATTERN).expect("static host pattern is valid"),
        file: Regex::new(FILE_PATTERN).expect("static file pattern is valid"),
        secret: Regex::new(SECRET_PATTERN).expect("static secret pattern is valid"),
        seeds: build_seed_regex(seeds),
        extra: build_extra_regex(extra_words),
        operator: Mutex::new(OperatorTerms::default()),
        managed_secrets: Mutex::new(ManagedSecrets::default()),
        glyph: REDACT_GLYPH.to_string(),
    }
}

/// Derive program-name seeds from the engagement scope and build a redactor.
/// Each scope host (a leading `*.` wildcard stripped) contributes its non-TLD
/// labels of length >= [`SCOPE_SEED_MIN_LABEL`] as seeds, so the program's bare
/// name is masked in prose — not just as an FQDN (the structural host rule
/// already covers the FQDN). The `>= 4` floor skips generic labels like
/// `api`/`com`/`www`/`dev` that would mangle ordinary text. An explicit operator
/// word list catches anything shorter or more specific.
pub fn build_for(scope: &[String], extra_words: &[String]) -> Redactor {
    let mut seeds = BTreeSet::new();
    for host in scope {
        let h = host.trim().trim_start_matches("*.");
        if h.is_empty() {
            continue;
        }
        let labels: Vec<&str> = h.split('.').collect();
        let take = labels.len().saturating_sub(1); // drop the TLD (last label)
        for label in &labels[..take] {
            if label.chars().count() >= SCOPE_SEED_MIN_LABEL {
                seeds.insert(label.to_string());
            }
        }
    }
    build(&seeds, extra_words)
}

/// Redact `s` with the given redactor, or return it unchanged when redaction is
/// off. Display/line builders call this on each sensitive field **before**
/// composing and width-truncating, so a token clipped at the edge can never leak.
pub fn mask_opt(red: Option<&Redactor>, s: &str) -> String {
    match red {
        Some(r) => r.mask(s),
        None => s.to_string(),
    }
}

/// Parse an operator redaction word list: one word/phrase per line; trims each
/// line, drops blank lines and `#` comments, dedupes preserving first-seen order.
pub fn parse_wordlist(contents: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in contents.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if seen.insert(t.to_string()) {
            out.push(t.to_string());
        }
    }
    out
}

/// How a redacted span is rewritten. Operator-selectable (`--redact-style`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RedactStyle {
    /// Equal-length [`REDACT_GLYPH`] runs. Conservative, layout-preserving. The default.
    #[default]
    Mask,
    /// Entity-consistent labels (`HOST-1`, `IP-2`) so the stream stays followable.
    Pseudonym,
}

impl RedactStyle {
    /// Parse the `--redact-style` value; `None` if unrecognized.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mask" | "masked" => Some(Self::Mask),
            "pseudonym" | "pseudonyms" | "alias" => Some(Self::Pseudonym),
            _ => None,
        }
    }
}

/// **Sticky one-way** activation. Once [`activate`](Self::activate)d, redaction
/// cannot be turned back off until the process exits — there is deliberately no
/// method that clears it. This is a code-owned safety surface (see `CLAUDE.md`
/// §4): a runtime key or a prompt-injected instruction can turn redaction *on*,
/// never off. Pinned by `activation_is_sticky_one_way`.
#[derive(Debug)]
pub struct RedactionState {
    on: AtomicBool,
}

impl RedactionState {
    /// Start in the given state (`true` = already redacting, e.g. `--redacted`).
    pub fn new(on: bool) -> Self {
        Self {
            on: AtomicBool::new(on),
        }
    }
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }
    /// Turn redaction ON. Idempotent, and irreversible by design.
    pub fn activate(&self) {
        self.on.store(true, Ordering::SeqCst);
    }
}

/// The single chokepoint every display/stream/export sink routes through. Holds
/// the sticky [`RedactionState`], the detector [`Redactor`], the render
/// [`RedactStyle`], and (for pseudonyms) the per-run entity table behind a mutex
/// so it can be shared across the async loop. [`render`](Self::render) masks only
/// while redaction is on; otherwise it passes text through unchanged — that
/// difference is the dual channel (full-fidelity local data vs the redacted
/// presentation surface).
pub struct RedactionChannel {
    state: RedactionState,
    redactor: Redactor,
    style: RedactStyle,
    pseudonyms: Mutex<Pseudonymizer>,
}

impl RedactionChannel {
    /// Build a channel. `on` seeds the sticky state (`--redacted`).
    pub fn new(redactor: Redactor, style: RedactStyle, on: bool) -> Self {
        Self {
            state: RedactionState::new(on),
            redactor,
            style,
            pseudonyms: Mutex::new(Pseudonymizer::default()),
        }
    }

    /// A channel that never redacts: off, with a trivial (scope-less) detector.
    /// For `App::default`, tests, and any display sink constructed before the real
    /// channel is wired — [`render`](Self::render) is then a pure pass-through.
    pub fn disabled() -> Self {
        Self::new(build(&BTreeSet::new(), &[]), RedactStyle::Mask, false)
    }
    pub fn is_on(&self) -> bool {
        self.state.is_on()
    }
    /// Activate redaction (sticky — never turns back off).
    pub fn activate(&self) {
        self.state.activate();
    }
    /// Register the operator's own submitted input, so a prompt the model quotes
    /// back is masked in agent output (`[thinking]`/answer/activity) too, not just
    /// in the operator's own turn echo (see [`OperatorTerms`]). Safe to call when
    /// redaction is off (it only affects rendering, which is a pass-through then).
    pub fn note_operator_input(&self, text: &str) {
        self.redactor.add_operator_input(text);
    }
    /// Register managed broker secrets on this channel so they are always scrubbed
    /// fail-closed on the display/log surface (even when `--redacted` is off).
    pub fn register_secrets<I, S>(&self, secrets: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.redactor.register_secrets(secrets);
    }
    /// Render `s` for the presentation channel: redact when on, pass through when
    /// off (still scrubbing any managed credential-broker secrets fail-closed).
    /// Callers route **every** displayed/exported string through this and
    /// redact **before** any width-truncation.
    pub fn render(&self, s: &str) -> String {
        if !self.state.is_on() {
            return self.redactor.mask_managed_secrets(s);
        }
        match self.style {
            RedactStyle::Mask => self.redactor.mask(s),
            RedactStyle::Pseudonym => {
                let mut p = self.pseudonyms.lock().expect("pseudonym mutex poisoned");
                self.redactor.apply(s, &mut *p)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor_for(names: &[&str]) -> Redactor {
        let seeds: BTreeSet<String> = names.iter().map(|s| s.to_string()).collect();
        build(&seeds, &[])
    }

    /// Assert the whole input masks to one run of REDACT_GLYPH of equal length.
    fn assert_fully_masked(r: &Redactor, s: &str) {
        assert_eq!(
            r.mask(s),
            REDACT_GLYPH.repeat(s.chars().count()),
            "not fully masked: {s:?}"
        );
    }

    // -- structural detectors (ported parity with agent-bbs) ----------------

    #[test]
    fn redacts_hostnames_including_multilabel_tlds() {
        let r = redactor_for(&[]);
        assert_fully_masked(&r, "acme.com");
        assert_fully_masked(&r, "api.acme-corp.co.jp");
        assert_fully_masked(&r, "db.internal.net:5432/health");
        let s = "see www.example.us now";
        let m = r.mask(s);
        assert_eq!(m.chars().count(), s.chars().count());
        assert!(!m.contains("example"), "host leaked: {m}");
        assert!(
            m.starts_with("see ") && m.ends_with(" now"),
            "prose eaten: {m}"
        );
        assert_eq!(r.mask("version 1.2.3 shipped"), "version 1.2.3 shipped");
    }

    #[test]
    fn redacts_urls_whole() {
        let r = redactor_for(&[]);
        assert_fully_masked(&r, "https://acme.com/users/1?x=2");
        assert_fully_masked(&r, "ftp://files.example.org/a.txt");
        let s = "open http://a.b.co.jp/p then stop";
        let m = r.mask(s);
        assert_eq!(m.chars().count(), s.chars().count());
        assert!(
            !m.contains("http") && !m.contains("co.jp"),
            "url leaked: {m}"
        );
        assert!(m.starts_with("open ") && m.ends_with(" then stop"));
    }

    #[test]
    fn redacts_ipv4_but_not_version_strings() {
        let r = redactor_for(&[]);
        assert_fully_masked(&r, "192.168.0.1");
        assert_fully_masked(&r, "8.8.8.8");
        let s = "connect to 8.8.4.4 ok";
        let m = r.mask(s);
        assert_eq!(m.chars().count(), s.chars().count());
        assert!(!m.contains("8.8.4.4"), "ip leaked: {m}");
        assert_eq!(r.mask("ver 1.2.3 ok"), "ver 1.2.3 ok");
    }

    #[test]
    fn redacts_ipv6_but_not_clock_timestamps() {
        let r = redactor_for(&[]);
        assert_fully_masked(&r, "::1");
        assert_fully_masked(&r, "fe80::1");
        assert_fully_masked(&r, "2001:db8::ff00:42:8329");
        assert_eq!(r.mask("17:26:26"), "17:26:26");
        assert_eq!(r.mask("at 09:05:59 done"), "at 09:05:59 done");
    }

    #[test]
    fn ipv6_detector_ignores_code_paths() {
        let r = redactor_for(&[]);
        // Rust/C++ path separators `::` abut non-hex identifier letters → spared.
        for src in [
            "ToolError::Exec refused",
            "use std::collections::HashMap;",
            "call foo::bar() now",
            "self::engagement::check",
        ] {
            assert_eq!(r.mask(src), src, "code path masked: {src:?}");
        }
        // Real addresses still mask.
        assert_fully_masked(&r, "fe80::1");
        assert_fully_masked(&r, "::1");
        let s = "peer 2001:db8::1 up";
        let m = r.mask(s);
        assert!(!m.contains("2001"), "ipv6 leaked: {m}");
        assert!(m.starts_with("peer ") && m.ends_with(" up"));
    }

    #[test]
    fn code_and_config_filenames_are_masked() {
        // Operator request (2026-10-28): under redaction every filename-shaped token is
        // masked (livestream safety), including the code/config files the host pass spares.
        // The host spare now only keeps them off the HOST label; the FILE pass masks them.
        let r = redactor_for(&[]);
        for (src, leak) in [
            ("edit main.rs now", "main.rs"),
            ("see Cargo.toml here", "Cargo.toml"),
            ("the README.md file", "README.md"),
            ("load settings.json", "settings.json"),
        ] {
            let m = r.mask(src);
            assert!(!m.contains(leak), "filename leaked: {src:?} -> {m:?}");
            assert_eq!(
                m.chars().count(),
                src.chars().count(),
                "width changed: {m:?}"
            );
        }
        // Real hostnames (non-code TLDs) still mask.
        assert_fully_masked(&r, "api.acme.com");
        assert_fully_masked(&r, "evil.net");
    }

    #[test]
    fn composed_line_leaks_nothing_sensitive() {
        // All passes compose on one line: URL, host, absolute path (+ its filename),
        // a high-entropy token, an IPv4, a bare filename, and the scope seed.
        let r = redactor_for(&["acme.com"]);
        let s = "GET https://api.acme.com/v1 from /mnt/secrets/key.pem token \
                 sk_live_ABCDEFGHIJKLMNOP0123456789 ip 10.1.2.3 file report.pdf";
        let m = r.mask(s);
        for leak in [
            "acme",
            "api.acme",
            "/mnt/secrets",
            "key.pem",
            "sk_live_ABCDEFGHIJKLMNOP",
            "10.1.2.3",
            "report.pdf",
        ] {
            assert!(!m.contains(leak), "leaked {leak:?} in: {m}");
        }
    }

    #[test]
    fn with_glyph_overrides_the_mask_char() {
        // Themeable mask glyph (`[theme].redacted_glyph`; the 4d seam).
        let r = redactor_for(&[]).with_glyph("#");
        assert_eq!(r.mask("acme.com"), "#".repeat(8));
        // Only the first char is kept; a multi-byte char works; empty keeps the default.
        let r2 = redactor_for(&[]).with_glyph("█ignored");
        assert_eq!(r2.mask("ab.cd"), "█".repeat(5));
        let r3 = redactor_for(&[]).with_glyph("");
        assert_eq!(r3.mask("ab.cd"), REDACT_GLYPH.repeat(5));
    }

    #[test]
    fn masks_absolute_directory_paths() {
        let r = redactor_for(&[]);
        for p in ["/etc", "/mnt/tmp", "/usr/local/bin", "/var/log/syslog"] {
            assert_fully_masked(&r, p);
        }
        // Surrounding text + the char before the path are preserved.
        let m = r.mask("cd /mnt/tmp done");
        assert!(
            !m.contains("/mnt") && !m.contains("tmp"),
            "path leaked: {m}"
        );
        assert!(m.starts_with("cd ") && m.ends_with(" done"), "{m}");
        assert_eq!(m.chars().count(), "cd /mnt/tmp done".chars().count());
    }

    #[test]
    fn path_detector_leaves_word_slashes_alone() {
        // A slash after a word char is not a path boundary.
        let r = redactor_for(&[]);
        for s in ["and/or", "TCP/IP", "read/write access", "either/or"] {
            assert_eq!(r.mask(s), s, "false path mask: {s:?}");
        }
    }

    #[test]
    fn masks_filenames_but_spares_prose_and_versions() {
        let r = redactor_for(&[]);
        for f in ["main.rs", "report.pdf", "app.min.js", "data.v2", "a.py"] {
            let m = r.mask(&format!("x {f} y"));
            assert!(!m.contains(f), "filename leaked: {f} -> {m}");
        }
        // Prose abbreviations + version numbers are not filename-shaped enough → survive.
        for s in ["e.g", "i.e", "U.S", "1.2.3", "v1.2", "3.14"] {
            assert_eq!(r.mask(s), s, "false filename mask: {s:?}");
        }
    }

    #[test]
    fn redacts_emails_whole_including_domain() {
        let r = redactor_for(&[]);
        assert_fully_masked(&r, "user@acme.com");
        assert_fully_masked(&r, "First.Last+tag@mail.co.jp");
        let s = "ping bob@example.org please";
        let m = r.mask(s);
        assert_eq!(m.chars().count(), s.chars().count());
        assert!(
            !m.contains("bob") && !m.contains("example"),
            "email leaked: {m}"
        );
    }

    // -- new detectors: JWT / API keys / high-entropy secrets ---------------

    #[test]
    fn redacts_jwt_whole() {
        let r = redactor_for(&[]);
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let s = format!("token {jwt} sent");
        let m = r.mask(&s);
        assert_eq!(m.chars().count(), s.chars().count());
        assert!(!m.contains("eyJ"), "jwt leaked: {m}");
        assert!(m.starts_with("token ") && m.ends_with(" sent"));
    }

    #[test]
    fn redacts_known_api_key_shapes() {
        let r = redactor_for(&[]);
        for key in [
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_1234567890abcdefghijklmnopqrstuvwx",
            "sk-abcdefghijklmnopqrstuvwxyz0123456789",
        ] {
            let s = format!("key={key};");
            let m = r.mask(&s);
            assert_eq!(m.chars().count(), s.chars().count());
            assert!(!m.contains(key), "api key leaked: {m}");
        }
    }

    #[test]
    fn high_entropy_secret_masked_but_prose_word_spared() {
        let r = redactor_for(&[]);
        // A mixed, high-entropy token: masked.
        let secret = "xK9mPq2wLz7bRt4vNc8hYd3jFg5sQw";
        assert_fully_masked(&r, secret);
        // A long all-lowercase word (no digit/mixed-case/special): spared by the
        // mixedness gate even though its entropy is high.
        let word = "loremipsumdolorsitametconsectetur";
        assert_eq!(r.mask(word), word, "ordinary long word must survive");
        // A long low-entropy run: spared.
        let repeat = "aaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(r.mask(repeat), repeat);
    }

    #[test]
    fn hex_token_with_digits_is_masked() {
        let r = redactor_for(&[]);
        let sha = "0a1b2c3d4e5f60718293a4b5c6d7e8f901234567"; // 40-char hex
        assert_fully_masked(&r, sha);
    }

    // -- program-name seeds --------------------------------------------------

    #[test]
    fn seed_masks_full_name_and_subtokens_case_insensitively() {
        let r = redactor_for(&["acme-corp"]);
        assert_eq!(r.mask("acme-corp"), REDACT_GLYPH.repeat(9));
        assert_eq!(r.mask("ACME-Corp"), REDACT_GLYPH.repeat(9));
        // embedded in a username (not a hostname): only the seed token masks
        assert_eq!(
            r.mask("claude-acme-003"),
            format!("claude-{}-003", REDACT_GLYPH.repeat(4))
        );
        assert_eq!(r.mask("hello world"), "hello world");
    }

    #[test]
    fn structural_and_seed_redaction_compose() {
        let r = redactor_for(&["acme"]);
        let src = "acme at https://acme.com/x and foo.org";
        let m = r.mask(src);
        assert!(!m.contains("acme"), "seed leak: {m}");
        assert!(!m.contains("foo.org"), "host leak: {m}");
        assert!(!m.contains("http"), "url leak: {m}");
        assert_eq!(m.chars().count(), src.chars().count());
    }

    // -- scope-derived seeding ----------------------------------------------

    #[test]
    fn build_for_seeds_program_name_from_scope_and_skips_generic_labels() {
        let r = build_for(
            &["*.acme.com".to_string(), "api.example.org".to_string()],
            &[],
        );
        // bare program names in prose are masked
        assert_eq!(
            r.mask("the acme login"),
            format!("the {} login", REDACT_GLYPH.repeat(4))
        );
        assert_eq!(
            r.mask("example portal"),
            format!("{} portal", REDACT_GLYPH.repeat(7))
        );
        // generic/TLD labels are not seeded (would mangle prose)
        assert_eq!(r.mask("the api is slow"), "the api is slow");
        assert_eq!(r.mask("dotcom era"), "dotcom era"); // 'com' not seeded
        // and the FQDN is still fully masked by the structural host rule
        assert_fully_masked(&r, "api.acme.com");
    }

    #[test]
    fn empty_scope_still_redacts_structurally() {
        let r = build_for(&[], &[]);
        assert_fully_masked(&r, "acme.com");
        assert_eq!(r.mask("plain prose"), "plain prose");
    }

    // -- length preservation -------------------------------------------------

    #[test]
    fn mask_preserves_char_length() {
        let r = redactor_for(&["acme-corp", "widgets"]);
        for s in [
            "acme-corp/widgets #1",
            "ACME here",
            "claude-widgets-007: hi",
        ] {
            assert_eq!(
                r.mask(s).chars().count(),
                s.chars().count(),
                "length changed for {s:?}"
            );
        }
    }

    #[test]
    fn mask_is_idempotent() {
        let r = redactor_for(&["acme"]);
        let once = r.mask("acme at https://acme.com and 10.0.0.1");
        assert_eq!(
            r.mask(&once),
            once,
            "masking an already-masked string changed it"
        );
    }

    // -- operator word list + mangling --------------------------------------

    fn redactor_with_words(words: &[&str]) -> Redactor {
        let extra: Vec<String> = words.iter().map(|s| s.to_string()).collect();
        build(&BTreeSet::new(), &extra)
    }

    #[test]
    fn mangle_matches_case_leet_and_separators() {
        let r = redactor_with_words(&["Apple"]);
        for v in ["apple", "APPLE", "aPPLE"] {
            assert_fully_masked(&r, v);
        }
        assert_fully_masked(&r, "a.p.p.l.e");
        assert_fully_masked(&r, "a-p-p-l-e");
        assert_fully_masked(&r, "App1e");
        assert_fully_masked(&r, "@pp1e");
        assert_eq!(r.mask("banana"), "banana");
    }

    #[test]
    fn parse_wordlist_trims_comments_blanks_and_dedupes() {
        let contents = "# a comment\n  Apple\n\nacme corp\n# another\nApple\n\tWidgets\n";
        assert_eq!(
            parse_wordlist(contents),
            vec!["Apple", "acme corp", "Widgets"]
        );
    }

    #[test]
    fn empty_or_comment_only_wordlist_yields_no_extra_regex() {
        assert!(parse_wordlist("# just a comment\n\n   \n").is_empty());
        let r = redactor_with_words(&[]);
        assert_fully_masked(&r, "acme.com"); // structural still works
    }

    #[test]
    fn mask_opt_passthrough_when_off() {
        let r = redactor_for(&[]);
        assert_eq!(mask_opt(None, "https://acme.com"), "https://acme.com");
        assert_eq!(
            mask_opt(Some(&r), "https://acme.com"),
            REDACT_GLYPH.repeat(16)
        );
    }

    #[test]
    fn shannon_entropy_orders_as_expected() {
        assert!(shannon_entropy("aaaaaaaa") < 0.5);
        assert!(shannon_entropy("abcdefgh") > 2.5);
        assert!(shannon_entropy("xK9mPq2wLz7bRt4v") > shannon_entropy("aaaabbbbccccdddd"));
    }

    // -- Slice 4b: sticky state, dual-channel, pseudonyms -------------------

    #[test]
    fn activation_is_sticky_one_way() {
        // Off → activate → on, and it can never go back (no clearing method
        // exists; this pins the sticky one-way invariant).
        let s = RedactionState::new(false);
        assert!(!s.is_on());
        s.activate();
        assert!(s.is_on());
        s.activate(); // idempotent
        assert!(s.is_on());
        // A channel starting on cannot be turned off either.
        let on = RedactionState::new(true);
        assert!(on.is_on());
    }

    #[test]
    fn channel_off_passes_through_on_masks() {
        let off = RedactionChannel::new(build_for(&[], &[]), RedactStyle::Mask, false);
        assert_eq!(off.render("https://acme.com"), "https://acme.com");
        // Full-fidelity (off) vs redacted (on) is the dual channel.
        let on = RedactionChannel::new(build_for(&[], &[]), RedactStyle::Mask, true);
        assert_eq!(on.render("https://acme.com"), REDACT_GLYPH.repeat(16));
    }

    #[test]
    fn channel_activate_is_sticky() {
        let c = RedactionChannel::new(build_for(&[], &[]), RedactStyle::Mask, false);
        assert_eq!(c.render("acme.com"), "acme.com");
        c.activate();
        assert_eq!(c.render("acme.com"), REDACT_GLYPH.repeat(8));
        // No way back: still redacting.
        assert!(c.is_on());
    }

    #[test]
    fn redact_style_parses_known_values() {
        assert_eq!(RedactStyle::parse("mask"), Some(RedactStyle::Mask));
        assert_eq!(
            RedactStyle::parse("Pseudonym"),
            Some(RedactStyle::Pseudonym)
        );
        assert_eq!(RedactStyle::parse("alias"), Some(RedactStyle::Pseudonym));
        assert_eq!(RedactStyle::parse("nope"), None);
        assert_eq!(RedactStyle::default(), RedactStyle::Mask);
    }

    #[test]
    fn pseudonyms_are_entity_consistent_and_typed() {
        let c = RedactionChannel::new(
            build_for(&["*.acme.com".to_string()], &[]),
            RedactStyle::Pseudonym,
            true,
        );
        // Same host (ignoring port/path) → same label; a different host → a new one.
        assert_eq!(c.render("GET acme.com/login"), "GET HOST-1");
        assert_eq!(c.render("GET acme.com:443/logout"), "GET HOST-1");
        assert_eq!(c.render("then other.org"), "then HOST-2");
        // IPv4 + IPv6 share the IP space (one counter), numbered in first-seen order.
        assert_eq!(c.render("10.0.0.1 and fe80::1"), "IP-1 and IP-2");
        // The same IP again reuses its label.
        assert_eq!(c.render("back to 10.0.0.1"), "back to IP-1");
        // The bare program name is a NAME; prose around it survives.
        assert_eq!(c.render("the acme dashboard"), "the NAME-1 dashboard");
    }

    #[test]
    fn pseudonym_leaks_no_sensitive_content() {
        let c = RedactionChannel::new(build_for(&[], &[]), RedactStyle::Pseudonym, true);
        let out = c.render("login user@acme.com via https://acme.com/auth");
        assert!(!out.contains("acme"), "host/email leaked: {out}");
        assert!(!out.contains("http"), "url leaked: {out}");
        assert!(
            out.contains("EMAIL-1") && out.contains("URL-1"),
            "labels missing: {out}"
        );
    }

    // -- operator-input phrases (prompt quoted back in agent output) --------

    #[test]
    fn operator_input_is_masked_when_quoted_in_agent_output() {
        let c = RedactionChannel::new(build_for(&[], &[]), RedactStyle::Mask, true);
        // A model restating the operator's prose (no structural entity) leaks it...
        let quote = "The user wants me to enumerate the staging dashboard thoroughly.";
        assert!(c.render(quote).contains("enumerate the staging dashboard"));
        // ...until the operator's input is registered; then the quoted phrase masks
        // wherever it appears (here embedded in a larger model sentence).
        c.note_operator_input("enumerate the staging dashboard thoroughly");
        let out = c.render(quote);
        assert!(
            !out.contains("enumerate the staging dashboard"),
            "operator prompt leaked in agent output: {out}"
        );
        // Equal-length; prose outside the quote survives.
        assert_eq!(out.chars().count(), quote.chars().count());
        assert!(out.starts_with("The user wants me to "));
    }

    #[test]
    fn operator_input_masked_before_entities_so_whole_quote_masks() {
        // A quote containing a scope entity masks as ONE block, not just the entity
        // — the operator pass runs before the entity passes.
        let c = RedactionChannel::new(
            build_for(&["*.acme.com".to_string()], &[]),
            RedactStyle::Mask,
            true,
        );
        c.note_operator_input("test the acme login flow");
        let out = c.render("Plan: test the acme login flow next.");
        assert!(
            !out.contains("test the") && !out.contains("login") && !out.contains("acme"),
            "quote not fully masked: {out}"
        );
        assert!(out.starts_with("Plan: ") && out.ends_with(" next."));
    }

    #[test]
    fn operator_input_short_lines_are_not_seeded() {
        // A too-short line must not become a substring mask (would hit "ok" inside
        // "booking"); the OPERATOR_MIN_PHRASE floor prevents fragment matches.
        let c = RedactionChannel::new(build_for(&[], &[]), RedactStyle::Mask, true);
        c.note_operator_input("ok");
        assert_eq!(c.render("booking okay today"), "booking okay today");
    }

    #[test]
    fn operator_input_pseudonym_is_consistent() {
        let c = RedactionChannel::new(build_for(&[], &[]), RedactStyle::Pseudonym, true);
        c.note_operator_input("probe the internal metrics endpoint");
        let out = c.render("Reasoning: probe the internal metrics endpoint, then report.");
        assert!(
            !out.contains("probe the internal metrics endpoint"),
            "operator prompt leaked: {out}"
        );
        assert!(out.contains("INPUT-1"), "operator label missing: {out}");
    }
}
