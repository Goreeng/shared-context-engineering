pub(crate) mod bash_policy;
pub(crate) mod conversation;
pub(crate) mod diff_trace;

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::services::agent_trace_db::repository::RepositoryAgentTraceDb;
use crate::services::observability::traits::Logger;

use super::runtime::{current_unix_time_ms, open_agent_trace_db_for_hook_runtime, read_hook_stdin};

pub(crate) const EMPTY_HOOK_OUTPUT: &str = "{}";

pub(crate) const ANTIGRAVITY_EDIT_TOOL_NAMES: &[&str] = &[
    "edit_file",
    "write_file",
    "replace_file_content",
    "multi_replace_file_content",
    "write_to_file",
];

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub(crate) struct AntigravityToolCall {
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) args: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub(crate) struct AntigravityHookEvent {
    #[serde(default)]
    pub(crate) hook_event_name: Option<String>,
    #[serde(default)]
    pub(crate) conversation_id: Option<String>,
    #[serde(default)]
    pub(crate) workspace_paths: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) transcript_path: Option<String>,
    #[serde(default)]
    pub(crate) artifact_directory_path: Option<String>,
    #[serde(default)]
    pub(crate) model_name: Option<String>,
    #[serde(default)]
    pub(crate) last_user_input: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) step_idx: Option<i64>,
    #[serde(default)]
    pub(crate) invocation_num: Option<i64>,
    #[serde(default)]
    pub(crate) initial_num_steps: Option<i64>,
    #[serde(default)]
    pub(crate) tool_call: Option<AntigravityToolCall>,
    #[serde(default)]
    pub(crate) error: Option<String>,
    #[serde(default)]
    pub(crate) execution_num: Option<i64>,
    #[serde(default)]
    pub(crate) termination_reason: Option<String>,
    #[serde(default)]
    pub(crate) fully_idle: Option<bool>,
    #[serde(default)]
    pub(crate) continuation_active: Option<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AntigravityDispatchArm {
    PreToolUseRunCommand,
    PreToolUseEdit,
    PostToolUseEdit,
    PreInvocation,
    Stop,
    Ignored,
}

fn is_edit_tool(name: &str) -> bool {
    ANTIGRAVITY_EDIT_TOOL_NAMES.contains(&name)
}

fn classify_antigravity_event(event: &AntigravityHookEvent) -> AntigravityDispatchArm {
    let tool_name = event
        .tool_call
        .as_ref()
        .and_then(|tool| tool.name.as_deref());

    match (event.hook_event_name.as_deref(), tool_name) {
        (Some("PreToolUse"), Some("run_command")) => AntigravityDispatchArm::PreToolUseRunCommand,
        (Some("PreToolUse"), Some(name)) if is_edit_tool(name) => {
            AntigravityDispatchArm::PreToolUseEdit
        }
        (Some("PostToolUse"), Some(name)) if is_edit_tool(name) => {
            AntigravityDispatchArm::PostToolUseEdit
        }
        (Some("PreInvocation"), _) => AntigravityDispatchArm::PreInvocation,
        (Some("Stop"), _) => AntigravityDispatchArm::Stop,
        _ => AntigravityDispatchArm::Ignored,
    }
}

pub(crate) async fn run_antigravity_subcommand<L: Logger>(
    repository_root: &Path,
    logger: Option<&L>,
) -> String {
    let stdin_payload = match read_hook_stdin() {
        Ok(payload) => payload,
        Err(error) => return log_antigravity_fail_open(&error, logger, None, None),
    };

    run_antigravity_subcommand_from_payload(repository_root, &stdin_payload, logger).await
}

pub(crate) async fn run_antigravity_subcommand_from_payload<L: Logger>(
    repository_root: &Path,
    stdin_payload: &str,
    logger: Option<&L>,
) -> String {
    run_antigravity_subcommand_from_payload_with(
        repository_root,
        stdin_payload,
        logger,
        current_unix_time_ms,
        open_agent_trace_db_for_hook_runtime,
    )
    .await
}

async fn run_antigravity_subcommand_from_payload_with<L, F, O>(
    repository_root: &Path,
    stdin_payload: &str,
    logger: Option<&L>,
    now: F,
    open_db: O,
) -> String
where
    L: Logger,
    F: FnOnce() -> Result<i64>,
    O: std::ops::AsyncFnOnce(&Path, &'static str) -> Result<RepositoryAgentTraceDb>,
{
    let event: AntigravityHookEvent = match serde_json::from_str(stdin_payload)
        .context("Failed to parse Antigravity hook JSON payload from STDIN.")
    {
        Ok(event) => event,
        Err(error) => return log_antigravity_fail_open(&error, logger, None, None),
    };

    let result = match classify_antigravity_event(&event) {
        AntigravityDispatchArm::PreToolUseRunCommand => {
            bash_policy::handle(repository_root, &event)
        }
        AntigravityDispatchArm::PreToolUseEdit => {
            diff_trace::handle_pre_tool_use(repository_root, &event).await
        }
        AntigravityDispatchArm::PostToolUseEdit => {
            diff_trace::handle(repository_root, &event, now, open_db).await
        }
        AntigravityDispatchArm::PreInvocation => {
            conversation::handle_pre_invocation(repository_root, &event, now, open_db).await
        }
        AntigravityDispatchArm::Stop => {
            conversation::handle_stop(repository_root, &event, now, open_db).await
        }
        AntigravityDispatchArm::Ignored => Ok(EMPTY_HOOK_OUTPUT.to_string()),
    };

    match result {
        Ok(output) => output,
        Err(error) => log_antigravity_fail_open(
            &error,
            logger,
            event.hook_event_name.as_deref(),
            event.conversation_id.as_deref(),
        ),
    }
}

fn log_antigravity_fail_open<L: Logger>(
    error: &anyhow::Error,
    logger: Option<&L>,
    hook_event_name: Option<&str>,
    conversation_id: Option<&str>,
) -> String {
    if let Some(logger) = logger {
        let error_text = error.to_string();
        let event_name = hook_event_name.unwrap_or("");
        logger.error(
            "sce.hooks.antigravity.fail_open",
            "Antigravity hook failed open.",
            &[("hook_event_name", event_name), ("error", &error_text)],
            conversation_id,
        );
    }
    EMPTY_HOOK_OUTPUT.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_supported_antigravity_events() {
        let pre_cmd: AntigravityHookEvent = serde_json::from_str(
            r#"{"hookEventName":"PreToolUse","toolCall":{"id":"t1","name":"run_command","args":{"CommandLine":"ls"}}}"#,
        )
        .unwrap();
        assert_eq!(
            classify_antigravity_event(&pre_cmd),
            AntigravityDispatchArm::PreToolUseRunCommand
        );

        let post_edit: AntigravityHookEvent = serde_json::from_str(
            r#"{"hookEventName":"PostToolUse","toolCall":{"id":"t2","name":"edit_file","args":{"Path":"src/lib.rs"}}}"#,
        )
        .unwrap();
        assert_eq!(
            classify_antigravity_event(&post_edit),
            AntigravityDispatchArm::PostToolUseEdit
        );

        let pre_inv: AntigravityHookEvent =
            serde_json::from_str(r#"{"hookEventName":"PreInvocation","invocationNum":0}"#).unwrap();
        assert_eq!(
            classify_antigravity_event(&pre_inv),
            AntigravityDispatchArm::PreInvocation
        );

        let stop: AntigravityHookEvent =
            serde_json::from_str(r#"{"hookEventName":"Stop"}"#).unwrap();
        assert_eq!(
            classify_antigravity_event(&stop),
            AntigravityDispatchArm::Stop
        );

        let ignored: AntigravityHookEvent = serde_json::from_str(
            r#"{"hookEventName":"PreToolUse","toolCall":{"id":"t3","name":"read_file","args":{}}}"#,
        )
        .unwrap();
        assert_eq!(
            classify_antigravity_event(&ignored),
            AntigravityDispatchArm::Ignored
        );
    }
}
