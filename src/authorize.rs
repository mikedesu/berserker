//! The structural authorization chokepoint every tool call passes through
//! before it executes.
//!
//! **Low friction is the thesis** (see `CLAUDE.md`): the default posture is
//! *allow*. berserker does not nag for permission on ordinary local tool use.
//! The chokepoint exists so that engagement rules (scope / rate / self-ID, added
//! in the next slice) and a small irreversible-damage denylist can block —
//! silently and deterministically — without the loop ever having a per-tool
//! "may I?" convention that a prompt injection could flip. A denial is returned
//! to the model as a defect (a tool error), never surfaced as a human prompt.
//!
//! This is a code-owned safety surface: authorizers must be cheap and
//! deterministic, never a model prompt. The full ordered ruleset
//! (allow/deny, wildcards, last-match-wins) lands with the engagement gates;
//! Slice 1 ships the trait, the chokepoint, and the default-allow posture with
//! the deny path wired.

/// What the authorizer decided for one tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Allow,
    Deny,
}

/// An authorization decision: the effect, plus a reason the model is shown when
/// denied (so it can pivot).
#[derive(Debug, Clone)]
pub struct Decision {
    pub effect: Effect,
    pub reason: Option<String>,
}

impl Decision {
    pub fn allow() -> Self {
        Decision {
            effect: Effect::Allow,
            reason: None,
        }
    }
    pub fn deny(reason: impl Into<String>) -> Self {
        Decision {
            effect: Effect::Deny,
            reason: Some(reason.into()),
        }
    }
}

/// The tool call being authorized. Slice 2 enriches this with parsed arguments
/// (so `shell` can gate on the parsed command, not the raw string).
#[derive(Debug, Clone, Copy)]
pub struct Invocation<'a> {
    pub tool: &'a str,
}

/// Decides whether a tool call may run.
pub trait Authorizer: Send + Sync {
    fn authorize(&self, call: &Invocation) -> Decision;
}

/// The default posture: allow everything. (Engagement gates and the
/// irreversible-damage denylist layer on top in Slice 2.)
pub struct AllowAll;

impl Authorizer for AllowAll {
    fn authorize(&self, _call: &Invocation) -> Decision {
        Decision::allow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DenyTool(&'static str);
    impl Authorizer for DenyTool {
        fn authorize(&self, call: &Invocation) -> Decision {
            if call.tool == self.0 {
                Decision::deny(format!("{} is not permitted here", self.0))
            } else {
                Decision::allow()
            }
        }
    }

    #[test]
    fn allow_all_allows() {
        assert_eq!(
            AllowAll.authorize(&Invocation { tool: "shell" }).effect,
            Effect::Allow
        );
    }

    #[test]
    fn deny_tool_blocks_only_its_target() {
        let a = DenyTool("shell");
        let denied = a.authorize(&Invocation { tool: "shell" });
        assert_eq!(denied.effect, Effect::Deny);
        assert!(denied.reason.unwrap().contains("shell"));
        assert_eq!(
            a.authorize(&Invocation { tool: "read_file" }).effect,
            Effect::Allow
        );
    }
}
