use anyhow::{anyhow, bail, Context, Result};
use serde_json::{Map, Value};

pub(super) const HOOK_EVENT_NAME_FIELD: &str = "hookEventName";
pub(super) const CONVERSATION_ID_FIELD: &str = "conversationId";
pub(super) const CWD_FIELD: &str = "cwd";
pub(super) const WORKSPACE_PATHS_FIELD: &str = "workspacePaths";
pub(super) const MODEL_NAME_FIELD: &str = "modelName";
pub(super) const TRANSCRIPT_PATH_FIELD: &str = "transcriptPath";
pub(super) const TOOL_CALL_FIELD: &str = "toolCall";
pub(super) const STEP_IDX_FIELD: &str = "stepIdx";
pub(super) const PROVENANCE_FIELD: &str = "provenance";

pub(super) const ANTIGRAVITY_TRACKED_TOOL_RUN_COMMAND: &str = "run_command";

pub(super) const HOOK_EVENT_PRE_TOOL_USE: &str = "PreToolUse";
pub(super) const HOOK_EVENT_POST_TOOL_USE: &str = "PostToolUse";
pub(super) const HOOK_EVENT_STOP: &str = "Stop";

pub(super) const TRACKED_MUTATION_TOOL_NAMES: &[&str] = &[
    ANTIGRAVITY_TRACKED_TOOL_RUN_COMMAND,
    "edit_file",
    "write_file",
    "replace_file_content",
    "multi_replace_file_content",
    "write_to_file",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AntigravityHookEvent {
    PreToolUse(AntigravityToolExecution),
    PostToolUse(AntigravityToolIdentity),
    Stop(AntigravitySessionIdentity),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AntigravityToolIdentity {
    pub conversation_id: String,
    pub cwd: String,
    pub tool_name: String,
    pub tool_use_id: String,
}

impl AntigravityToolIdentity {
    pub(crate) fn attempt_key(&self) -> AttemptKey {
        AttemptKey {
            session_id: self.conversation_id.clone(),
            tool_use_id: self.tool_use_id.clone(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AntigravityToolExecution {
    pub identity: AntigravityToolIdentity,
    pub model_name: Option<String>,
    pub transcript_path: Option<String>,
    pub tool_args: Option<Value>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AntigravitySessionIdentity {
    pub conversation_id: String,
    pub cwd: String,
}

#[allow(clippy::struct_field_names)]
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) struct AttemptKey {
    pub session_id: String,
    pub tool_use_id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ToolClassification {
    TrackedMutation,
    Untracked,
}

pub(crate) fn classify_tool(tool_name: &str) -> ToolClassification {
    if TRACKED_MUTATION_TOOL_NAMES.contains(&tool_name) {
        ToolClassification::TrackedMutation
    } else {
        ToolClassification::Untracked
    }
}

const ANTIGRAVITY_SCOPE_ID_SCHEME: &str = "ag-tool-v1";

pub(crate) fn format_antigravity_scope_id(attempt_seq: u64, key: &AttemptKey) -> String {
    format!(
        "{ANTIGRAVITY_SCOPE_ID_SCHEME}|n={attempt_seq}|s={}:{}|t={}:{}",
        key.session_id.len(),
        key.session_id,
        key.tool_use_id.len(),
        key.tool_use_id,
    )
}

pub(crate) fn antigravity_scope_start_event_id(scope_id: &str) -> String {
    format!("{scope_id}|start")
}

pub(crate) fn antigravity_scope_close_event_id(scope_id: &str) -> String {
    format!("{scope_id}|close")
}

pub(crate) fn parse_antigravity_hook_event(stdin_payload: &str) -> Result<AntigravityHookEvent> {
    if stdin_payload.trim().is_empty() {
        bail!(validation_error(
            "expected a JSON object, got an empty payload"
        ));
    }

    let parsed: Value = serde_json::from_str(stdin_payload)
        .with_context(|| validation_error("expected valid JSON"))?;
    let object = parsed
        .as_object()
        .ok_or_else(|| anyhow!(validation_error("expected a JSON object")))?;

    let hook_event_name = required_non_blank_str(object, HOOK_EVENT_NAME_FIELD)?;

    match hook_event_name.as_str() {
        HOOK_EVENT_PRE_TOOL_USE => parse_pre_tool_use(object).map(AntigravityHookEvent::PreToolUse),
        HOOK_EVENT_POST_TOOL_USE => {
            parse_tool_identity(object).map(AntigravityHookEvent::PostToolUse)
        }
        HOOK_EVENT_STOP => parse_session_identity(object).map(AntigravityHookEvent::Stop),
        other => bail!(validation_error(&format!(
            "unsupported hookEventName '{other}'"
        ))),
    }
}

fn parse_pre_tool_use(object: &Map<String, Value>) -> Result<AntigravityToolExecution> {
    let identity = parse_tool_identity(object)?;
    let tool_args = object
        .get(TOOL_CALL_FIELD)
        .and_then(Value::as_object)
        .and_then(|tool| tool.get("args"))
        .cloned();

    Ok(AntigravityToolExecution {
        identity,
        model_name: optional_non_blank_str(object, MODEL_NAME_FIELD),
        transcript_path: optional_non_blank_str(object, TRANSCRIPT_PATH_FIELD),
        tool_args,
    })
}

fn parse_tool_identity(object: &Map<String, Value>) -> Result<AntigravityToolIdentity> {
    let conversation_id = required_non_blank_str(object, CONVERSATION_ID_FIELD)?;
    let cwd = resolve_cwd(object)?;

    let tool_call = object
        .get(TOOL_CALL_FIELD)
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!(validation_error("missing required object field 'toolCall'")))?;

    let tool_name = required_non_blank_str(tool_call, "name")?;
    let tool_use_id = optional_non_blank_str(tool_call, "id")
        .or_else(|| {
            object
                .get(STEP_IDX_FIELD)
                .and_then(Value::as_i64)
                .map(|step| format!("step-{step}"))
        })
        .ok_or_else(|| {
            anyhow!(validation_error(
                "missing required non-empty 'toolCall.id' (or 'stepIdx')"
            ))
        })?;

    Ok(AntigravityToolIdentity {
        conversation_id,
        cwd,
        tool_name,
        tool_use_id,
    })
}

fn parse_session_identity(object: &Map<String, Value>) -> Result<AntigravitySessionIdentity> {
    Ok(AntigravitySessionIdentity {
        conversation_id: required_non_blank_str(object, CONVERSATION_ID_FIELD)?,
        cwd: resolve_cwd(object)?,
    })
}

fn resolve_cwd(object: &Map<String, Value>) -> Result<String> {
    if let Some(cwd) = optional_non_blank_str(object, CWD_FIELD) {
        return Ok(cwd);
    }
    if let Some(first_workspace) = object
        .get(WORKSPACE_PATHS_FIELD)
        .and_then(Value::as_array)
        .and_then(|paths| paths.first())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        return Ok(first_workspace.to_string());
    }
    bail!(validation_error(
        "missing required non-empty 'cwd' (or 'workspacePaths')"
    ))
}

fn required_non_blank_str(object: &Map<String, Value>, field: &str) -> Result<String> {
    optional_non_blank_str(object, field).ok_or_else(|| {
        anyhow!(validation_error(&format!(
            "missing or empty required string field '{field}'"
        )))
    })
}

fn optional_non_blank_str(object: &Map<String, Value>, field: &str) -> Option<String> {
    object
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn validation_error(detail: &str) -> String {
    format!("Invalid Antigravity mutation-scope hook payload: {detail}.")
}
