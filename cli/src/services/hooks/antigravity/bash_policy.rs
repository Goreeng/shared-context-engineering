use std::path::Path;

use anyhow::{Context, Result};
use serde_json::json;

use crate::services::bash_policy::{
    evaluate_bash_command_policy, format_policy_block_message, PolicyEvaluation,
};
use crate::services::config;

use super::{AntigravityHookEvent, EMPTY_HOOK_OUTPUT};

pub(crate) enum AntigravityBashPolicyDecision {
    Allowed,
    Blocked(String),
}

pub(crate) fn evaluate_antigravity_bash_policy(
    repository_root: &Path,
    command: &str,
) -> Result<AntigravityBashPolicyDecision> {
    let policy_config = config::resolve_bash_policy_runtime_config(repository_root)
        .context("Failed to resolve bash policy configuration for Antigravity PreToolUse.")?;

    decision_from_evaluation(evaluate_bash_command_policy(
        command,
        policy_config.as_ref(),
    ))
}

fn decision_from_evaluation(evaluation: PolicyEvaluation) -> Result<AntigravityBashPolicyDecision> {
    match evaluation {
        PolicyEvaluation::Allowed { .. } => Ok(AntigravityBashPolicyDecision::Allowed),
        PolicyEvaluation::Blocked { policy, .. } => Ok(AntigravityBashPolicyDecision::Blocked(
            antigravity_bash_policy_deny_response(&format_policy_block_message(&policy))?,
        )),
    }
}

fn antigravity_bash_policy_deny_response(reason: &str) -> Result<String> {
    serde_json::to_string(&json!({
        "decision": "deny",
        "reason": reason
    }))
    .context("Failed to serialize Antigravity PreToolUse deny response.")
}

pub(crate) fn bash_command_from_tool_args(tool_args: Option<&serde_json::Value>) -> Result<&str> {
    tool_args
        .and_then(|value| {
            value
                .get("CommandLine")
                .or_else(|| value.get("command"))
                .and_then(serde_json::Value::as_str)
        })
        .filter(|command| !command.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid Antigravity PreToolUse run_command payload: toolCall.args.CommandLine must be a non-empty string."
            )
        })
}

pub(super) fn handle(repository_root: &Path, event: &AntigravityHookEvent) -> Result<String> {
    let command =
        bash_command_from_tool_args(event.tool_call.as_ref().and_then(|call| call.args.as_ref()))?;

    Ok(
        match evaluate_antigravity_bash_policy(repository_root, command)? {
            AntigravityBashPolicyDecision::Allowed => EMPTY_HOOK_OUTPUT.to_string(),
            AntigravityBashPolicyDecision::Blocked(response) => response,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_command_line_or_command() {
        let camel = serde_json::json!({"CommandLine": "cargo test"});
        assert_eq!(
            bash_command_from_tool_args(Some(&camel)).unwrap(),
            "cargo test"
        );

        let lower = serde_json::json!({"command": "git status"});
        assert_eq!(
            bash_command_from_tool_args(Some(&lower)).unwrap(),
            "git status"
        );

        let blank = serde_json::json!({"CommandLine": "   "});
        assert!(bash_command_from_tool_args(Some(&blank)).is_err());
    }

    #[test]
    fn serializes_protojson_deny_response() {
        let raw = antigravity_bash_policy_deny_response("Use nix flake check").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["decision"], "deny");
        assert_eq!(parsed["reason"], "Use nix flake check");
    }
}
