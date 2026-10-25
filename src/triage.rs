//! The code-owned finding **quality gate** — the Phase-5 analog of the redactor and
//! the `StopEngine`: deterministic, **platform-neutral**, fail-closed, and the
//! most-tested code in the slice.
//!
//! berserker judges finding strength on its **own** [`Severity`] scale
//! (`Critical..Info`), never a platform's. A small native **baseline map**
//! ([`baseline_severity`]) seeds that judgment from the vulnerability class — using
//! BugCrowd's VRT as the starter dataset, but as data we can grow, not a concept
//! baked into the logic. Each platform (BugCrowd `P1..P5`, others later) is a thin
//! **label mapping** on top ([`bugcrowd_priority`]).
//!
//! The gate's heart is the **impact gate** (data must ACTUALLY FLOW ⇒ `Reportable`,
//! else `ChainElement`) and the **over-claim reject** (a claimed severity/priority
//! that exceeds what the evidence demonstrates — the adversarial-triage mismatch).
//! It never argues severity up; it only ever caps a claim to the evidence. Report
//! *generation* (the BugCrowd markdown, `check_report.py` lint, the VRT path string)
//! stays in the operator's Python `write-report` skill, driven via the 5d runner —
//! this gate is the native "is it real, and how strong?" decision only.

use std::collections::HashSet;

use crate::session::{Finding, FindingKind, Priority, Severity};

/// Native baseline strength per vulnerability class, seeded from BugCrowd's VRT (the
/// starter dataset — grow this over time). Keyed by the platform-neutral dotted
/// `vuln_class`; lookup falls back along the dotted hierarchy (so
/// `xss.reflected.non-self` → `xss.reflected` → `xss`). An unrecognized class is
/// [`Severity::Unknown`], so the gate leans on demonstrated evidence, never a guess.
const BASELINE: &[(&str, Severity)] = &[
    ("rce", Severity::Critical),
    ("sqli", Severity::Critical),
    ("sql-injection", Severity::Critical),
    ("auth-bypass", Severity::Critical),
    ("authentication-bypass", Severity::Critical),
    ("account-takeover", Severity::Critical),
    ("ssti", Severity::High),
    ("ssrf", Severity::High),
    ("xxe", Severity::High),
    ("lfi", Severity::High),
    ("rfi", Severity::High),
    ("idor", Severity::High),
    ("bola", Severity::High),
    ("privilege-escalation", Severity::High),
    ("subdomain-takeover", Severity::High),
    ("xss.stored", Severity::High),
    ("xss", Severity::Medium),
    ("xss.reflected", Severity::Medium),
    ("xss.dom", Severity::Medium),
    ("csrf", Severity::Medium),
    ("open-redirect", Severity::Low),
    ("information-disclosure", Severity::Low),
    ("info-leak", Severity::Low),
    ("clickjacking", Severity::Low),
    ("xss.self", Severity::Info),
    ("missing-security-header", Severity::Info),
    ("rate-limit", Severity::Info),
];

/// The baseline [`Severity`] for a vulnerability class, with dotted-hierarchy
/// fallback. Empty/unrecognized ⇒ [`Severity::Unknown`].
pub fn baseline_severity(vuln_class: &str) -> Severity {
    let key = vuln_class.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Severity::Unknown;
    }
    let mut cur = key.as_str();
    loop {
        if let Some((_, sev)) = BASELINE.iter().find(|(k, _)| *k == cur) {
            return *sev;
        }
        match cur.rfind('.') {
            Some(i) => cur = &cur[..i],
            None => return Severity::Unknown,
        }
    }
}

/// BugCrowd's `P1..P5` **label** for a native severity (the thin platform layer).
pub fn bugcrowd_priority(sev: Severity) -> Priority {
    match sev {
        Severity::Critical => Priority::P1,
        Severity::High => Priority::P2,
        Severity::Medium => Priority::P3,
        Severity::Low => Priority::P4,
        Severity::Info => Priority::P5,
        Severity::Unknown => Priority::Tbd,
    }
}

/// The strongest severity the **evidence alone** supports, capped by the class
/// baseline — independent of any claim on the finding. This is what a claim is
/// checked against.
pub fn demonstrated_severity(f: &Finding) -> Severity {
    // Evidence tier: how far the proof actually goes (data must flow to climb).
    let evidence_tier = if f.kind != FindingKind::Proven || f.evidence.poc_path.trim().is_empty() {
        Severity::Low // a lead / no live PoC
    } else if f.evidence.recovered_value.trim().is_empty() {
        Severity::Medium // a PoC, but no recovered data (flow not shown)
    } else if f.impact.demonstrated_count.is_none() {
        Severity::High // data flowed, but no measured blast radius
    } else {
        Severity::Critical // proven + recovered value + a measured count
    };
    let base = baseline_severity(&f.vuln_class);
    if base == Severity::Unknown {
        // No recognized class: evidence alone caps at High (never auto-Critical).
        min_sev(evidence_tier, Severity::High)
    } else {
        min_sev(base, evidence_tier)
    }
}

fn min_sev(a: Severity, b: Severity) -> Severity {
    if a.rank() <= b.rank() { a } else { b }
}

/// BugCrowd priority strength (P1 strongest); `Tbd` = 0.
fn priority_strength(p: Priority) -> u8 {
    match p {
        Priority::P1 => 5,
        Priority::P2 => 4,
        Priority::P3 => 3,
        Priority::P4 => 2,
        Priority::P5 => 1,
        Priority::Tbd => 0,
    }
}

/// The gate's verdict. `Reject` carries the fail-closed reasons (most-severe first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// A standalone, bankable finding: data flows end-to-end with a reproducible PoC.
    Reportable,
    /// Not a standalone report — a lead/sub-step that may compose into a chain.
    ChainElement,
    /// Fail-closed: the record over-claims or is structurally invalid.
    Reject(Vec<String>),
}

/// Judge a finding. Hard rejects (fail-closed) run first — a self-rated title, a
/// "proven" claim without a PoC, a severity or priority stamped **above** the
/// evidence. If none fire, the binary **impact gate** decides Reportable vs
/// ChainElement: data must ACTUALLY FLOW (live PoC + a recovered value + a measured
/// count WITH its denominator + a restraint line). No hybrid.
pub fn gate(f: &Finding) -> Verdict {
    let mut rejects = Vec::new();

    // You do not rate your own severity (the adversarial-triage ban on self-rating).
    if let Some(found) = inline_self_rating(&f.title) {
        rejects.push(format!(
            "title self-rates a priority ('{found}') — severity is the triager's to assign, not yours"
        ));
    }
    // A "proven" finding must be reproducible.
    if f.kind == FindingKind::Proven && f.evidence.poc_path.trim().is_empty() {
        rejects.push("kind is 'proven' but no PoC path is recorded".into());
    }
    // The heart: a claimed severity above what the evidence demonstrates.
    let demonstrated = demonstrated_severity(f);
    if f.severity != Severity::Unknown && f.severity.rank() > demonstrated.rank() {
        rejects.push(format!(
            "claimed severity '{}' exceeds what the evidence demonstrates ('{}')",
            f.severity.as_str(),
            demonstrated.as_str()
        ));
    }
    // A platform priority label stamped above the native severity.
    if f.priority != Priority::Tbd && f.severity != Severity::Unknown {
        let implied = bugcrowd_priority(f.severity);
        if priority_strength(f.priority) > priority_strength(implied) {
            rejects.push(format!(
                "priority '{}' is stamped above the finding's severity '{}' (would be '{}')",
                f.priority.as_str(),
                f.severity.as_str(),
                implied.as_str()
            ));
        }
    }

    if !rejects.is_empty() {
        return Verdict::Reject(rejects);
    }

    // Impact gate (binary, no hybrid): DATA MUST ACTUALLY FLOW.
    if f.kind == FindingKind::Proven
        && !f.evidence.poc_path.trim().is_empty()
        && !f.evidence.recovered_value.trim().is_empty()
        && f.impact.demonstrated_count.is_some()
        && f.impact.denominator.is_some()
        && !f.impact.restraint.trim().is_empty()
    {
        Verdict::Reportable
    } else {
        Verdict::ChainElement
    }
}

/// Advisory warnings (never change the verdict) — the quality nudges the house
/// `check_report.py` would also raise. A `Reportable`/`ChainElement` finding is
/// still fine with warnings; they flag what to tighten before a report.
pub fn lint(f: &Finding) -> Vec<String> {
    let mut w = Vec::new();
    if f.impact.restraint.trim().is_empty() {
        w.push("no blast-radius restraint line (state what you deliberately did NOT do)".into());
    }
    if f.kind == FindingKind::Proven
        && f.impact.demonstrated_count.is_some()
        && f.impact.denominator.is_none()
    {
        w.push("a measured count has no denominator (a number needs its out-of-N)".into());
    }
    if f.attacker_goal.trim().is_empty() {
        w.push("no end-to-end attacker goal stated".into());
    }
    if !f.evidence.poc_path.trim().is_empty() && f.evidence.liveness.is_none() {
        w.push("the PoC has no liveness fingerprint (md5/bytes)".into());
    }
    const HEDGES: &[&str] = &[
        "might",
        "maybe",
        "possibly",
        "could be",
        "appears to",
        "seems",
    ];
    let lt = f.title.to_ascii_lowercase();
    if HEDGES.iter().any(|h| lt.contains(h)) {
        w.push("title hedges (might/maybe/possibly) — a finding is demonstrated or it is a chain element".into());
    }
    w
}

/// Non-blocking duplicate scan: flag the ids of existing findings that **might** be
/// the same issue as `candidate` — same vuln class with moderate title overlap, or
/// strong title overlap regardless of class. It only *flags* for the operator; it
/// never merges (identity stays the stable `id`, never a content hash). Cross-program
/// dedupe stays the operator's Python `report-matrix` tooling.
pub fn dup_scan<'a>(candidate: &Finding, existing: &'a [Finding]) -> Vec<&'a str> {
    let cand = title_tokens(&candidate.title);
    existing
        .iter()
        .filter(|e| e.id != candidate.id)
        .filter(|e| {
            let same_class = !candidate.vuln_class.trim().is_empty()
                && candidate
                    .vuln_class
                    .eq_ignore_ascii_case(e.vuln_class.trim());
            let overlap = token_overlap(&cand, &title_tokens(&e.title));
            (same_class && overlap >= 0.34) || overlap >= 0.6
        })
        .map(|e| e.id.as_str())
        .collect()
}

/// A standalone `P1`..`P5` token in a title (a self-rated priority), uppercased.
fn inline_self_rating(title: &str) -> Option<String> {
    for tok in title.split(|c: char| !c.is_ascii_alphanumeric()) {
        let b = tok.as_bytes();
        if b.len() == 2 && (b[0] == b'P' || b[0] == b'p') && (b'1'..=b'5').contains(&b[1]) {
            return Some(tok.to_ascii_uppercase());
        }
    }
    None
}

/// Normalized title tokens (lowercase alphanumeric words ≥ 3 chars) for overlap.
fn title_tokens(title: &str) -> HashSet<String> {
    title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 3)
        .map(|t| t.to_ascii_lowercase())
        .collect()
}

/// Jaccard overlap of two token sets (0.0 when both empty).
fn token_overlap(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    inter / union
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Evidence, Impact, Liveness};

    /// A fully-proven, impact-demonstrated IDOR (severity capped at the class baseline).
    fn proven_finding() -> Finding {
        Finding {
            id: "f1".into(),
            session_id: "s1".into(),
            title: "IDOR on /api/invoices/{id}".into(),
            vuln_class: "idor".into(),
            severity: Severity::High,
            vrt_path: "Broken Access Control > IDOR".into(),
            priority: Priority::P2,
            status: Default::default(),
            kind: FindingKind::Proven,
            impact: Impact {
                demonstrated_count: Some(3),
                denominator: Some(12_000),
                restraint: "stopped at 3 of my own test accounts".into(),
            },
            attacker_goal: "read another tenant's invoice".into(),
            evidence: Evidence {
                poc_path: "poc/idor.py".into(),
                recovered_value: "ACME-INV-2026-0007".into(),
                liveness: Some(Liveness {
                    md5: "d41d8cd98f00b204e9800998ecf8427e".into(),
                    bytes: 512,
                    when: "2026-10-25T12:00:00Z".into(),
                }),
            },
            discovery_credit: "berserker/deepseek-flash".into(),
            created: "2026-10-25T12:00:00Z".into(),
        }
    }

    #[test]
    fn baseline_maps_classes_with_dotted_hierarchy() {
        assert_eq!(baseline_severity("sqli"), Severity::Critical);
        assert_eq!(baseline_severity("idor"), Severity::High);
        assert_eq!(baseline_severity("xss.stored"), Severity::High);
        // Falls back along the hierarchy: non-self reflected XSS → xss.reflected → Medium.
        assert_eq!(
            baseline_severity("xss.reflected.non-self"),
            Severity::Medium
        );
        assert_eq!(baseline_severity("xss.dom.jquery"), Severity::Medium);
        assert_eq!(baseline_severity("xss.self"), Severity::Info);
        assert_eq!(baseline_severity("something-novel"), Severity::Unknown);
        assert_eq!(baseline_severity(""), Severity::Unknown);
    }

    #[test]
    fn bugcrowd_label_maps_from_severity() {
        assert_eq!(bugcrowd_priority(Severity::Critical), Priority::P1);
        assert_eq!(bugcrowd_priority(Severity::Medium), Priority::P3);
        assert_eq!(bugcrowd_priority(Severity::Info), Priority::P5);
        assert_eq!(bugcrowd_priority(Severity::Unknown), Priority::Tbd);
    }

    #[test]
    fn demonstrated_severity_is_capped_by_evidence_and_class() {
        let mut f = proven_finding();
        // idor baseline High, fully demonstrated ⇒ High (class caps the Critical tier).
        assert_eq!(demonstrated_severity(&f), Severity::High);

        // sqli baseline Critical, fully demonstrated ⇒ Critical.
        f.vuln_class = "sqli".into();
        assert_eq!(demonstrated_severity(&f), Severity::Critical);

        // No recovered value ⇒ flow not shown ⇒ capped Medium.
        f.evidence.recovered_value = "".into();
        assert_eq!(demonstrated_severity(&f), Severity::Medium);

        // No PoC at all ⇒ a lead ⇒ Low.
        f.evidence.poc_path = "".into();
        assert_eq!(demonstrated_severity(&f), Severity::Low);

        // Unknown class + full evidence ⇒ capped High, never auto-Critical.
        let mut g = proven_finding();
        g.vuln_class = "brand-new-thing".into();
        assert_eq!(demonstrated_severity(&g), Severity::High);
    }

    #[test]
    fn gate_passes_a_fully_proven_finding() {
        assert_eq!(gate(&proven_finding()), Verdict::Reportable);
    }

    #[test]
    fn gate_is_chain_element_when_impact_is_thin() {
        let mut f = proven_finding();
        // A 302/redirect-only style lead: a PoC exists but no data actually flowed.
        f.evidence.recovered_value = "".into();
        f.impact.demonstrated_count = None;
        f.impact.denominator = None;
        // Severity left unstated (the lead hasn't demonstrated its strength yet), so
        // there is no over-claim to reject — it is simply not a standalone report.
        f.severity = Severity::Unknown;
        assert_eq!(gate(&f), Verdict::ChainElement);
    }

    #[test]
    fn gate_rejects_severity_over_claim() {
        let mut f = proven_finding();
        f.vuln_class = "idor".into(); // baseline High
        f.severity = Severity::Critical; // claim above the baseline/evidence
        f.priority = Priority::Tbd; // isolate the severity reject
        match gate(&f) {
            Verdict::Reject(reasons) => {
                assert!(reasons.iter().any(|r| r.contains("exceeds")), "{reasons:?}")
            }
            other => panic!("expected Reject, got {other:?}"),
        }
    }

    #[test]
    fn gate_rejects_priority_stamped_above_severity() {
        let mut f = proven_finding();
        f.severity = Severity::Low;
        f.vuln_class = "open-redirect".into(); // baseline Low (so severity isn't the reject)
        f.priority = Priority::P1; // P1 label over a Low finding
        f.kind = FindingKind::ChainElement; // avoid the proven-no-poc path
        f.evidence.poc_path = "".into();
        match gate(&f) {
            Verdict::Reject(reasons) => {
                assert!(
                    reasons.iter().any(|r| r.contains("stamped above")),
                    "{reasons:?}"
                )
            }
            other => panic!("expected Reject, got {other:?}"),
        }
    }

    #[test]
    fn gate_rejects_self_rated_title_and_proven_without_poc() {
        let mut f = proven_finding();
        f.title = "P1 IDOR on invoices".into();
        assert!(matches!(gate(&f), Verdict::Reject(_)));

        let mut g = proven_finding();
        g.evidence.poc_path = "".into(); // proven but no PoC
        g.severity = Severity::Unknown; // isolate the proven-without-poc reject
        match gate(&g) {
            Verdict::Reject(reasons) => {
                assert!(
                    reasons.iter().any(|r| r.contains("no PoC path")),
                    "{reasons:?}"
                )
            }
            other => panic!("expected Reject, got {other:?}"),
        }
    }

    #[test]
    fn dup_scan_flags_same_class_overlap_only() {
        let a = proven_finding();
        let mut b = proven_finding();
        b.id = "f2".into();
        b.title = "IDOR on /api/invoices/{id} (duplicate route)".into();
        let mut c = proven_finding();
        c.id = "f3".into();
        c.vuln_class = "xss".into();
        c.title = "Reflected XSS in search box".into();

        let others = [b.clone(), c.clone()];
        let flags = dup_scan(&a, &others);
        assert_eq!(flags, vec!["f2"]); // same class + strong title overlap
        // The reflected-XSS finding is a different class with no title overlap ⇒ no flags.
        let set = [a, b];
        assert!(dup_scan(&c, &set).is_empty());
    }

    #[test]
    fn lint_flags_missing_restraint_and_hedges() {
        let mut f = proven_finding();
        f.impact.restraint = "".into();
        f.title = "IDOR that might expose invoices".into();
        let w = lint(&f);
        assert!(w.iter().any(|m| m.contains("restraint")), "{w:?}");
        assert!(w.iter().any(|m| m.contains("hedges")), "{w:?}");
        // A clean, fully-proven finding has no warnings.
        assert!(lint(&proven_finding()).is_empty());
    }
}
