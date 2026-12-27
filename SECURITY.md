# Security Policy

## Scope and Authorized Use

`berserker` is an agentic harness for authorized bug-bounty hunting and security research. Operators are responsible for ensuring all active testing targets authorized assets within program rules and safe-harbor terms.

## Security Boundaries

Code-enforced safety surfaces in `berserker` include:

- **Write confinement:** File tools and `shell` are confined to the workspace, explicit `--allow-write` roots, and scratch roots (`$TMPDIR`, `/tmp`, `/mnt/tmp`), backed by Linux Landlock when supported (disabled only under explicit `--slayer`).
- **Catastrophic-write floor:** Always active (including under `--slayer`); blocks writes to protected system paths (`/etc`, `/boot`, `/bin`, `/sbin`, `/lib*`, `/usr/{bin,sbin,lib*}`, `/proc`, `/sys`, real device nodes) and destructive `rm` invocations targeting system roots.
- **Redacted livestream mode (`--redacted`):** Sticky, one-way, fail-closed masking over rendered UI and `--log` sinks. Redaction is a strong livestream guard, not a complete DLP engine.
- **Prompt-injection boundary:** Tool output and working-directory project-context files are treated as untrusted data; code-owned safety tails are always appended last and cannot be removed by `BERSERKER.md`.
- **Credential isolation:** API keys are environment-only and never written to diagnostic journals. The Mythos bridge sidecar runs with a scrubbed environment that strips unrelated keys, tokens, proxy credentials, and custom headers.

## Reporting a Vulnerability

If you discover a security bug in `berserker` (such as a Landlock/parser confinement bypass, catastrophic-floor bypass, redaction leak, credential leak in logs/journals, or bridge sandbox escape):

- Do **not** open a public GitHub issue with exploit details or real secrets.
- Report it privately through **GitHub Security Advisories** (the repository's Security tab -> "Report a vulnerability").
- Include reproduction steps, OS/kernel version (noting Landlock availability via `berserker sandbox`), and expected vs. observed behavior.
- Never include real API keys, real bug-bounty target details, or live credentials in a report.
