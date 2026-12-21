use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::services::agent_trace_db::repository::RepositoryAgentTraceDb;
use crate::services::agent_trace_db::{
    InsertMessageInsert, InsertPartInsert, MessageRole, PartType,
};

use super::super::runtime::{prefixed_conversation_trace_session_id, ANTIGRAVITY_TOOL_NAME};
use super::{AntigravityHookEvent, EMPTY_HOOK_OUTPUT};

#[derive(Debug, Deserialize)]
struct TranscriptRecord {
    #[serde(default)]
    step_index: Option<i64>,
    #[serde(default, rename = "type")]
    record_type: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

pub(crate) struct LatestAssistantResponse {
    pub(crate) step_index: i64,
    pub(crate) content: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) model: Option<String>,
}

pub(super) async fn handle_pre_invocation<F, O>(
    repository_root: &Path,
    event: &AntigravityHookEvent,
    now: F,
    open_db: O,
) -> Result<String>
where
    F: FnOnce() -> Result<i64>,
    O: std::ops::AsyncFnOnce(&Path, &'static str) -> Result<RepositoryAgentTraceDb>,
{
    if event.invocation_num != Some(0) {
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    }

    let conversation_id =
        required_trimmed_field(event.conversation_id.as_deref(), "conversationId")?;
    let Some(prompt) = event
        .last_user_input
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };

    let generated_at_unix_ms = now()?;
    let mut db = open_db(
        repository_root,
        "Failed to open Agent Trace DB for Antigravity PreInvocation persistence.",
    )
    .await?;

    let prefixed_session_id =
        prefixed_conversation_trace_session_id(ANTIGRAVITY_TOOL_NAME, conversation_id);
    let step_anchor = event.initial_num_steps.unwrap_or(0);
    let message_id = format!("ag:{conversation_id}:{step_anchor}:user");

    db.insert_conversation_event(
        InsertMessageInsert {
            session_id: prefixed_session_id.clone(),
            message_id: message_id.clone(),
            role: MessageRole::User,
            generated_at_unix_ms,
        },
        InsertPartInsert {
            part_type: PartType::Text,
            text: prompt.to_string(),
            session_id: prefixed_session_id,
            message_id,
            generated_at_unix_ms,
            tool_call_id: None,
            agent_id: None,
            agent_type: None,
        },
    )
    .await
    .context("Failed to insert Antigravity PreInvocation user message event.")?;

    Ok(EMPTY_HOOK_OUTPUT.to_string())
}

pub(super) async fn handle_stop<F, O>(
    repository_root: &Path,
    event: &AntigravityHookEvent,
    now: F,
    open_db: O,
) -> Result<String>
where
    F: FnOnce() -> Result<i64>,
    O: std::ops::AsyncFnOnce(&Path, &'static str) -> Result<RepositoryAgentTraceDb>,
{
    let conversation_id =
        required_trimmed_field(event.conversation_id.as_deref(), "conversationId")?;
    let Some(transcript_path) = event
        .transcript_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };

    let Some(response) = read_latest_assistant_response(Path::new(transcript_path))? else {
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };

    let generated_at_unix_ms = now()?;
    let mut db = open_db(
        repository_root,
        "Failed to open Agent Trace DB for Antigravity Stop persistence.",
    )
    .await?;

    let prefixed_session_id =
        prefixed_conversation_trace_session_id(ANTIGRAVITY_TOOL_NAME, conversation_id);
    let message_id = format!("ag:{conversation_id}:{}:assistant", response.step_index);

    db.insert_conversation_event(
        InsertMessageInsert {
            session_id: prefixed_session_id.clone(),
            message_id: message_id.clone(),
            role: MessageRole::Assistant,
            generated_at_unix_ms,
        },
        InsertPartInsert {
            part_type: PartType::Text,
            text: response.content,
            session_id: prefixed_session_id,
            message_id,
            generated_at_unix_ms,
            tool_call_id: None,
            agent_id: None,
            agent_type: None,
        },
    )
    .await
    .context("Failed to insert Antigravity Stop assistant message event.")?;

    Ok(EMPTY_HOOK_OUTPUT.to_string())
}

pub(crate) fn read_latest_assistant_response(
    transcript_path: &Path,
) -> Result<Option<LatestAssistantResponse>> {
    let raw = match fs::read_to_string(transcript_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to read Antigravity transcript '{}'",
                    transcript_path.display()
                )
            });
        }
    };

    let mut latest = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<TranscriptRecord>(trimmed) else {
            continue;
        };
        if record.record_type.as_deref() != Some("PLANNER_RESPONSE") {
            continue;
        }
        let Some(content) = record.content.filter(|text| !text.trim().is_empty()) else {
            continue;
        };
        latest = Some(LatestAssistantResponse {
            step_index: record.step_index.unwrap_or(0),
            content,
            model: record.model.filter(|m| !m.trim().is_empty()),
        });
    }

    Ok(latest)
}

pub(crate) fn resolve_model_from_transcript(
    transcript_path: Option<&str>,
    fallback_model: Option<&str>,
) -> Option<String> {
    if let Some(path) = transcript_path.map(str::trim).filter(|p| !p.is_empty()) {
        if let Ok(raw) = fs::read_to_string(path) {
            let mut latest_model = None;
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(record) = serde_json::from_str::<TranscriptRecord>(trimmed) {
                    if record.record_type.as_deref() == Some("PLANNER_RESPONSE") {
                        if let Some(model) = record.model.filter(|m| !m.trim().is_empty()) {
                            latest_model = Some(model);
                        }
                    }
                }
            }
            if latest_model.is_some() {
                return latest_model;
            }
        }
    }

    fallback_model
        .map(str::trim)
        .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned)
}

fn required_trimmed_field<'a>(value: Option<&'a str>, field_name: &str) -> Result<&'a str> {
    match value.map(str::trim) {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(anyhow::anyhow!(
            "Invalid Antigravity hook payload: field '{field_name}' must be a non-empty string."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn extracts_latest_planner_response_with_content_and_model() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        fs::write(
            &path,
            concat!(
                r#"{"step_index":0,"type":"USER_INPUT","content":"hello"}"#,
                "\n",
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"gemini-4-neon-medium","tool_calls":[]}"#,
                "\n",
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","model":"gemini-4-neon-high","content":"All done."}"#,
                "\n"
            ),
        )
        .unwrap();

        let latest = read_latest_assistant_response(&path).unwrap().unwrap();
        assert_eq!(latest.step_index, 2);
        assert_eq!(latest.content, "All done.");
        assert_eq!(latest.model.as_deref(), Some("gemini-4-neon-high"));

        assert_eq!(
            resolve_model_from_transcript(path.to_str(), Some("auto")).as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(resolve_model_from_transcript(None, Some("auto")), None);
        assert_eq!(
            resolve_model_from_transcript(None, Some("gemini-4-neon")).as_deref(),
            Some("gemini-4-neon")
        );
    }
}
