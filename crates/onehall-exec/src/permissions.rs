//! Permission cards and questions of a dispatched run (design 1.6 #3,
//! decision record 3).
//!
//! A dispatched run must never wait for a person. Every card is answered at
//! once by the run's [`PermissionPolicy`]:
//!
//! * `allow` (tier "all", the default): the first `allow_once`, else
//!   `allow_always`.
//! * `deny` (tier "workspace" for Codex, whose own sandbox has approvals
//!   off): the first `reject_once`, else `reject_always`.
//! * `reads`: read/search cards allowed, the rest refused.
//! * `fail`, and the legacy `wait`: refuse, then end the run as "waiting for
//!   the owner" with the reason.
//!
//! When no suitable option exists, or the agent asks a *question*
//! (`elicitation/create`), nothing can answer for the owner: the card is
//! refused (cancelled) and the run is marked `needs_owner`. The question is
//! declined, never left open.
use crate::acp::{PermissionReply, PermissionRequest};
use onehall_core::permission::PermissionPolicy;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub reply: PermissionReply,
    /// Set when the owner has to look at this: the run ends as "waiting for
    /// the owner" with this reason.
    pub needs_owner: Option<String>,
}

fn describe(request: &PermissionRequest) -> String {
    let what = request.title.clone().unwrap_or_else(|| "a tool call".into());
    let kind = request.tool_kind.clone().unwrap_or_else(|| "other".into());
    format!("approval needed for {what} ({kind})")
}

pub fn decide(policy: PermissionPolicy, request: &PermissionRequest) -> Verdict {
    let allow = || request.option_of(&["allow_once", "allow_always"]).map(|o| PermissionReply::Select(o.id.clone()));
    let refuse = || {
        request
            .option_of(&["reject_once", "reject_always"])
            .map(|o| PermissionReply::Select(o.id.clone()))
            .unwrap_or(PermissionReply::Cancelled)
    };
    match policy {
        PermissionPolicy::Allow => match allow() {
            Some(reply) => Verdict { reply, needs_owner: None },
            None => Verdict {
                reply: refuse(),
                needs_owner: Some(format!("{}: the card offers no allow option", describe(request))),
            },
        },
        PermissionPolicy::Deny => Verdict { reply: refuse(), needs_owner: None },
        PermissionPolicy::Reads => {
            let reads = matches!(request.tool_kind.as_deref(), Some("read" | "search"));
            match (reads, allow()) {
                (true, Some(reply)) => Verdict { reply, needs_owner: None },
                _ => Verdict { reply: refuse(), needs_owner: None },
            }
        }
        PermissionPolicy::Fail | PermissionPolicy::Wait => {
            Verdict { reply: refuse(), needs_owner: Some(describe(request)) }
        }
    }
}

/// The reason recorded when the agent asks a question.
pub fn question_reason(params: &serde_json::Value) -> String {
    let message = params.get("message").and_then(|v| v.as_str()).unwrap_or("a question");
    let message: String = message.chars().take(200).collect();
    format!("the agent asked a question: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn card(kind: &str, options: &[(&str, &str)]) -> PermissionRequest {
        PermissionRequest::parse(&json!({
            "sessionId": "s", "toolCall": { "toolCallId": "t", "title": "Run it", "kind": kind },
            "options": options.iter().map(|(id, k)| json!({"optionId": id, "name": id, "kind": k})).collect::<Vec<_>>(),
        }))
    }
    const BOTH: &[(&str, &str)] = &[("n", "reject_once"), ("y", "allow_once")];

    #[test]
    fn permission_allow_tier_picks_allow_once_then_always() {
        let v = decide(PermissionPolicy::Allow, &card("execute", BOTH));
        assert_eq!(v, Verdict { reply: PermissionReply::Select("y".into()), needs_owner: None });
        let v = decide(PermissionPolicy::Allow, &card("execute", &[("a", "allow_always"), ("n", "reject_once")]));
        assert_eq!(v.reply, PermissionReply::Select("a".into()));
    }

    #[test]
    fn permission_allow_tier_with_no_allow_option_waits_for_the_owner() {
        let v = decide(PermissionPolicy::Allow, &card("execute", &[("n", "reject_once")]));
        assert_eq!(v.reply, PermissionReply::Select("n".into()));
        assert!(v.needs_owner.unwrap().contains("no allow option"));
    }

    #[test]
    fn permission_deny_tier_refuses_without_waiting() {
        let v = decide(PermissionPolicy::Deny, &card("edit", BOTH));
        assert_eq!(v, Verdict { reply: PermissionReply::Select("n".into()), needs_owner: None });
        // No reject option at all: cancel the card, never leave it open.
        let v = decide(PermissionPolicy::Deny, &card("edit", &[("y", "allow_once")]));
        assert_eq!(v.reply, PermissionReply::Cancelled);
    }

    #[test]
    fn permission_reads_tier_allows_only_reads_and_searches() {
        assert_eq!(decide(PermissionPolicy::Reads, &card("read", BOTH)).reply, PermissionReply::Select("y".into()));
        assert_eq!(decide(PermissionPolicy::Reads, &card("search", BOTH)).reply, PermissionReply::Select("y".into()));
        assert_eq!(decide(PermissionPolicy::Reads, &card("execute", BOTH)).reply, PermissionReply::Select("n".into()));
    }

    #[test]
    fn permission_fail_and_legacy_wait_refuse_and_name_the_owner() {
        for policy in [PermissionPolicy::Fail, PermissionPolicy::Wait] {
            let v = decide(policy, &card("execute", BOTH));
            assert_eq!(v.reply, PermissionReply::Select("n".into()));
            assert!(v.needs_owner.unwrap().contains("Run it"), "{policy:?}");
        }
    }

    #[test]
    fn permission_a_question_is_described_for_the_owner() {
        let reason = question_reason(&json!({"message": "Which database?"}));
        assert!(reason.contains("Which database?"));
    }
}
