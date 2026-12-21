use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::services::hooks;
use crate::services::hooks::antigravity::bash_policy::{
    bash_command_from_tool_args, evaluate_antigravity_bash_policy, AntigravityBashPolicyDecision,
};
use crate::services::hooks::antigravity::conversation::resolve_model_from_transcript;
use crate::services::hooks::antigravity::EMPTY_HOOK_OUTPUT;
use crate::services::hooks::runtime::{prefixed_diff_trace_session_id, ANTIGRAVITY_TOOL_NAME};
use crate::services::mutation_trace::runtime::resolve_git_dir;

use super::events::ANTIGRAVITY_TRACKED_TOOL_RUN_COMMAND;
use super::payload::{
    abandon_payload, flush_payload, pre_tool_use_deny_json, scope_boundary_payload,
    scope_start_payload,
};
use super::state;
use super::{
    antigravity_scope_close_event_id, antigravity_scope_start_event_id, classify_tool,
    parse_antigravity_hook_event, AntigravityHookEvent, AntigravityToolExecution, AttemptKey,
    ToolClassification,
};

pub(super) const ACTOR_KIND_ANTIGRAVITY: &str = "antigravity";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AntigravityScopeProvenance {
    pub session_id: String,
    pub model_id: Option<String>,
}

fn antigravity_scope_provenance(
    execution: &AntigravityToolExecution,
) -> AntigravityScopeProvenance {
    AntigravityScopeProvenance {
        session_id: prefixed_diff_trace_session_id(
            ANTIGRAVITY_TOOL_NAME,
            &execution.identity.conversation_id,
        ),
        model_id: resolve_model_from_transcript(
            execution.transcript_path.as_deref(),
            execution.model_name.as_deref(),
        ),
    }
}

const FAIL_CLOSED_DENY_REASON: &str =
    "SCE could not establish mutation attribution for this tool execution.";

const PRE_TOOL_USE_FAIL_CLOSED_EVENT: &str =
    "sce.hooks.antigravity_mutation_scope.pre_tool_use_fail_closed";

fn log_pre_tool_use_fail_closed<L: crate::services::observability::traits::Logger>(
    logger: Option<&L>,
    context: &str,
    error: &anyhow::Error,
) {
    if let Some(log) = logger {
        log.warn(
            PRE_TOOL_USE_FAIL_CLOSED_EVENT,
            &error.to_string(),
            &[("context", context)],
            None,
        );
    }
}

pub(crate) async fn run_antigravity_mutation_scope_subcommand<
    L: crate::services::observability::traits::Logger,
>(
    logger: Option<&L>,
) -> Result<String> {
    let stdin_payload = hooks::read_hook_stdin()?;
    run_antigravity_mutation_scope_from_payload(&stdin_payload, logger).await
}

pub(crate) async fn run_antigravity_mutation_scope_from_payload<
    L: crate::services::observability::traits::Logger,
>(
    stdin_payload: &str,
    logger: Option<&L>,
) -> Result<String> {
    let resolve_git_dir_fn = async |cwd: &str| resolve_git_dir(Path::new(cwd)).await;
    let seam_fn = async |repository_root: &Path, payload: &str, logger: Option<&L>| {
        hooks::mutation_scope::run_mutation_scope_from_payload(repository_root, payload, logger)
            .await
    };
    let bash_policy_fn = |repository_root: &Path, command: &str| {
        evaluate_antigravity_bash_policy(repository_root, command)
    };

    run_antigravity_mutation_scope_from_payload_with_seams(
        stdin_payload,
        logger,
        &resolve_git_dir_fn,
        &seam_fn,
        &bash_policy_fn,
    )
    .await
}

pub(super) async fn run_antigravity_mutation_scope_from_payload_with_seams<
    L: crate::services::observability::traits::Logger,
>(
    stdin_payload: &str,
    logger: Option<&L>,
    resolve_git_dir: &impl std::ops::AsyncFn(&str) -> Result<PathBuf>,
    seam: &impl std::ops::AsyncFn(&Path, &str, Option<&L>) -> Result<String>,
    evaluate_bash_policy: &impl Fn(&Path, &str) -> Result<AntigravityBashPolicyDecision>,
) -> Result<String> {
    let event = parse_antigravity_hook_event(stdin_payload)?;
    dispatch_antigravity_hook_event(event, logger, resolve_git_dir, seam, evaluate_bash_policy)
        .await
}

async fn dispatch_antigravity_hook_event<L: crate::services::observability::traits::Logger>(
    event: AntigravityHookEvent,
    logger: Option<&L>,
    resolve_git_dir: &impl std::ops::AsyncFn(&str) -> Result<PathBuf>,
    seam: &impl std::ops::AsyncFn(&Path, &str, Option<&L>) -> Result<String>,
    evaluate_bash_policy: &impl Fn(&Path, &str) -> Result<AntigravityBashPolicyDecision>,
) -> Result<String> {
    match event {
        AntigravityHookEvent::PreToolUse(execution) => Ok(handle_pre_tool_use(
            &execution,
            logger,
            resolve_git_dir,
            seam,
            evaluate_bash_policy,
        )
        .await),
        AntigravityHookEvent::PostToolUse(identity) => {
            if !matches!(
                classify_tool(&identity.tool_name),
                ToolClassification::TrackedMutation
            ) {
                return Ok(EMPTY_HOOK_OUTPUT.to_string());
            }

            let git_dir = resolve_git_dir(&identity.cwd).await?;
            let repository_root = Path::new(&identity.cwd);
            with_boundary_lock(&git_dir, async || {
                state::normalize_recovery_after_boundary_lock_acquired(&git_dir).await?;
                handle_close(
                    &git_dir,
                    repository_root,
                    &identity.attempt_key(),
                    logger,
                    seam,
                )
                .await
            })
            .await?;
            Ok(EMPTY_HOOK_OUTPUT.to_string())
        }
        AntigravityHookEvent::Stop(session) => {
            let git_dir = resolve_git_dir(&session.cwd).await?;
            let repository_root = Path::new(&session.cwd);
            let session_id = session.conversation_id.clone();
            with_boundary_lock(&git_dir, async || {
                state::normalize_recovery_after_boundary_lock_acquired(&git_dir).await?;
                cleanup_session_attempts(&git_dir, repository_root, &session_id, logger, seam).await
            })
            .await?;
            Ok(EMPTY_HOOK_OUTPUT.to_string())
        }
    }
}

async fn with_boundary_lock<T>(
    git_dir: &Path,
    operation: impl std::ops::AsyncFnOnce() -> Result<T>,
) -> Result<T> {
    state::BOUNDARY_LOCK
        .run_under_boundary(&state::adapter_state_dir(git_dir), operation)
        .await
}

enum PreToolUseOutcome {
    Continue,
    Deny,
}

enum BashPolicyPreflight {
    Allowed,
    Blocked(String),
    EvaluationFailed(anyhow::Error),
}

fn antigravity_bash_policy_preflight(
    repository_root: &Path,
    execution: &AntigravityToolExecution,
    evaluate_bash_policy: &impl Fn(&Path, &str) -> Result<AntigravityBashPolicyDecision>,
) -> BashPolicyPreflight {
    let command = match bash_command_from_tool_args(execution.tool_args.as_ref()) {
        Ok(command) => command,
        Err(error) => return BashPolicyPreflight::EvaluationFailed(error),
    };

    match evaluate_bash_policy(repository_root, command) {
        Ok(AntigravityBashPolicyDecision::Allowed) => BashPolicyPreflight::Allowed,
        Ok(AntigravityBashPolicyDecision::Blocked(response)) => {
            BashPolicyPreflight::Blocked(response)
        }
        Err(error) => BashPolicyPreflight::EvaluationFailed(error),
    }
}

enum Admission {
    Admitted(state::AllocatedAttempt),
    Denied,
}

async fn handle_pre_tool_use<L: crate::services::observability::traits::Logger>(
    execution: &AntigravityToolExecution,
    logger: Option<&L>,
    resolve_git_dir: &impl std::ops::AsyncFn(&str) -> Result<PathBuf>,
    seam: &impl std::ops::AsyncFn(&Path, &str, Option<&L>) -> Result<String>,
    evaluate_bash_policy: &impl Fn(&Path, &str) -> Result<AntigravityBashPolicyDecision>,
) -> String {
    let identity = &execution.identity;

    if !matches!(
        classify_tool(&identity.tool_name),
        ToolClassification::TrackedMutation
    ) {
        return EMPTY_HOOK_OUTPUT.to_string();
    }

    let repository_root = Path::new(&identity.cwd);

    if identity.tool_name == ANTIGRAVITY_TRACKED_TOOL_RUN_COMMAND {
        match antigravity_bash_policy_preflight(repository_root, execution, evaluate_bash_policy) {
            BashPolicyPreflight::Allowed => {}
            BashPolicyPreflight::Blocked(response) => return response,
            BashPolicyPreflight::EvaluationFailed(error) => {
                log_pre_tool_use_fail_closed(logger, "bash_policy_preflight", &error);
                return pre_tool_use_deny_json(FAIL_CLOSED_DENY_REASON);
            }
        }
    }

    let git_dir = match resolve_git_dir(&identity.cwd).await {
        Ok(git_dir) => git_dir,
        Err(error) => {
            log_pre_tool_use_fail_closed(logger, "resolve_git_dir", &error);
            return pre_tool_use_deny_json(FAIL_CLOSED_DENY_REASON);
        }
    };

    let key = identity.attempt_key();
    let provenance = antigravity_scope_provenance(execution);
    let outcome = with_boundary_lock(&git_dir, async || {
        state::normalize_recovery_after_boundary_lock_acquired(&git_dir).await?;

        match admit_or_recover(
            &git_dir,
            repository_root,
            &key,
            &identity.tool_name,
            logger,
            seam,
        )
        .await?
        {
            Admission::Admitted(allocated) => {
                establish_start(
                    &git_dir,
                    repository_root,
                    &allocated,
                    &provenance,
                    logger,
                    seam,
                )
                .await?;
                Ok(PreToolUseOutcome::Continue)
            }
            Admission::Denied => Ok(PreToolUseOutcome::Deny),
        }
    })
    .await;

    match outcome {
        Ok(PreToolUseOutcome::Continue) => EMPTY_HOOK_OUTPUT.to_string(),
        Ok(PreToolUseOutcome::Deny) => pre_tool_use_deny_json(FAIL_CLOSED_DENY_REASON),
        Err(error) => {
            log_pre_tool_use_fail_closed(logger, "antigravity_mutation_scope_pre_tool_use", &error);
            pre_tool_use_deny_json(FAIL_CLOSED_DENY_REASON)
        }
    }
}

async fn admit_or_recover<L: crate::services::observability::traits::Logger>(
    git_dir: &Path,
    repository_root: &Path,
    key: &AttemptKey,
    tool_name: &str,
    logger: Option<&L>,
    seam: &impl std::ops::AsyncFn(&Path, &str, Option<&L>) -> Result<String>,
) -> Result<Admission> {
    match state::admit_tracked_attempt(git_dir, key, tool_name).await? {
        state::AdmitDecision::Admitted(allocated) => Ok(Admission::Admitted(allocated)),
        state::AdmitDecision::RecoveryBlocked | state::AdmitDecision::UncertainAttemptBlocked => {
            Ok(Admission::Denied)
        }
        state::AdmitDecision::FlushClaimed { generation } => {
            match seam(repository_root, &flush_payload(), logger).await {
                Ok(_) => match state::complete_recovery_flush(git_dir, generation).await? {
                    state::RecoveryFlushCompletion::Cleared => {
                        match state::admit_tracked_attempt(git_dir, key, tool_name).await? {
                            state::AdmitDecision::Admitted(allocated) => {
                                Ok(Admission::Admitted(allocated))
                            }
                            _ => Ok(Admission::Denied),
                        }
                    }
                    state::RecoveryFlushCompletion::Superseded => Ok(Admission::Denied),
                },
                Err(error) => {
                    log_pre_tool_use_fail_closed(logger, "recovery_flush", &error);
                    state::relinquish_recovery_flush(git_dir, generation).await?;
                    Ok(Admission::Denied)
                }
            }
        }
    }
}

async fn establish_start<L: crate::services::observability::traits::Logger>(
    git_dir: &Path,
    repository_root: &Path,
    allocated: &state::AllocatedAttempt,
    provenance: &AntigravityScopeProvenance,
    logger: Option<&L>,
    seam: &impl std::ops::AsyncFn(&Path, &str, Option<&L>) -> Result<String>,
) -> Result<()> {
    if allocated.reused {
        return Ok(());
    }

    let key = AttemptKey {
        session_id: allocated.attempt.session_id.clone(),
        tool_use_id: allocated.attempt.tool_use_id.clone(),
    };
    let payload = scope_start_payload(
        &allocated.attempt.scope_id,
        &antigravity_scope_start_event_id(&allocated.attempt.scope_id),
        provenance,
    );

    match seam(repository_root, &payload, logger).await {
        Ok(_) => {
            state::mark_active(git_dir, &key).await?;
            Ok(())
        }
        Err(error) => {
            let _ = state::mark_recovery_pending(git_dir).await;
            Err(error)
        }
    }
}

async fn handle_close<L: crate::services::observability::traits::Logger>(
    git_dir: &Path,
    repository_root: &Path,
    key: &AttemptKey,
    logger: Option<&L>,
    seam: &impl std::ops::AsyncFn(&Path, &str, Option<&L>) -> Result<String>,
) -> Result<()> {
    let current = state::read_state(git_dir).await?;
    let Some(attempt) = current
        .attempts
        .iter()
        .find(|attempt| attempt.matches_key(key))
        .cloned()
    else {
        return Ok(());
    };

    let payload = scope_boundary_payload(
        "close",
        &attempt.scope_id,
        &antigravity_scope_close_event_id(&attempt.scope_id),
    );
    match seam(repository_root, &payload, logger).await {
        Ok(_) => {
            let _ = state::remove_attempt(git_dir, key).await?;
            Ok(())
        }
        Err(error) => {
            let _ = state::mark_recovery_pending(git_dir).await;
            Err(error)
        }
    }
}

async fn cleanup_session_attempts<L: crate::services::observability::traits::Logger>(
    git_dir: &Path,
    repository_root: &Path,
    session_id: &str,
    logger: Option<&L>,
    seam: &impl std::ops::AsyncFn(&Path, &str, Option<&L>) -> Result<String>,
) -> Result<()> {
    let current = state::read_state(git_dir).await?;
    let matching: Vec<_> = current
        .attempts
        .into_iter()
        .filter(|attempt| attempt.session_id == session_id)
        .collect();

    for attempt in matching {
        let key = AttemptKey {
            session_id: attempt.session_id.clone(),
            tool_use_id: attempt.tool_use_id.clone(),
        };
        match seam(repository_root, &abandon_payload(&attempt.scope_id), logger).await {
            Ok(_) => {
                let _ = state::remove_attempt(git_dir, &key).await?;
            }
            Err(error) => {
                let _ = state::mark_recovery_pending(git_dir).await;
                return Err(error);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;

    use crate::services::observability::traits::NoopLogger;

    use super::*;

    #[tokio::test]
    async fn tracks_pre_and_post_tool_use_and_clears_state() {
        let dir = TempDir::new().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let repo_cwd = dir.path().to_string_lossy().to_string();

        let recorded_payloads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_for_seam = Arc::clone(&recorded_payloads);
        let git_dir_for_resolver = git_dir.clone();

        let resolve = async move |_cwd: &str| Ok(git_dir_for_resolver.clone());
        let seam = async move |_root: &Path, payload: &str, _logger: Option<&NoopLogger>| {
            recorded_for_seam.lock().unwrap().push(payload.to_string());
            Ok(String::new())
        };
        let allow_bash = |_root: &Path, _cmd: &str| Ok(AntigravityBashPolicyDecision::Allowed);

        let pre_payload = serde_json::json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-123",
            "cwd": repo_cwd,
            "modelName": "gemini-4-neon",
            "toolCall": {
                "id": "toolu_01",
                "name": "edit_file",
                "args": { "Path": "src/main.rs" }
            }
        })
        .to_string();

        let pre_out = run_antigravity_mutation_scope_from_payload_with_seams(
            &pre_payload,
            None::<&NoopLogger>,
            &resolve,
            &seam,
            &allow_bash,
        )
        .await
        .unwrap();
        assert_eq!(pre_out, "{}");

        let post_payload = serde_json::json!({
            "hookEventName": "PostToolUse",
            "conversationId": "conv-123",
            "cwd": repo_cwd,
            "toolCall": {
                "id": "toolu_01",
                "name": "edit_file",
                "args": { "Path": "src/main.rs" }
            }
        })
        .to_string();

        let post_out = run_antigravity_mutation_scope_from_payload_with_seams(
            &post_payload,
            None::<&NoopLogger>,
            &resolve,
            &seam,
            &allow_bash,
        )
        .await
        .unwrap();
        assert_eq!(post_out, "{}");

        let payloads = recorded_payloads.lock().unwrap().clone();
        assert_eq!(payloads.len(), 2);
        let start_json: serde_json::Value = serde_json::from_str(&payloads[0]).unwrap();
        assert_eq!(start_json["operation"], "start");
        assert_eq!(start_json["actor_kind"], "antigravity");
        assert_eq!(start_json["provenance"]["session_id"], "ag_conv-123");
        assert_eq!(start_json["provenance"]["model_id"], "gemini-4-neon");

        let close_json: serde_json::Value = serde_json::from_str(&payloads[1]).unwrap();
        assert_eq!(close_json["operation"], "close");
        assert_eq!(close_json["actor_kind"], "antigravity");

        let final_state = state::read_state(&git_dir).await.unwrap();
        assert!(final_state.attempts.is_empty());
        assert_eq!(final_state.recovery, state::RecoveryState::Clear);
    }

    #[tokio::test]
    async fn fails_closed_on_pre_tool_use_when_seam_fails() {
        let dir = TempDir::new().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let repo_cwd = dir.path().to_string_lossy().to_string();

        let git_dir_for_resolver = git_dir.clone();
        let resolve = async move |_cwd: &str| Ok(git_dir_for_resolver.clone());
        let failing_seam =
            async move |_root: &Path, _payload: &str, _logger: Option<&NoopLogger>| {
                Err(anyhow::anyhow!("db unavailable"))
            };
        let allow_bash = |_root: &Path, _cmd: &str| Ok(AntigravityBashPolicyDecision::Allowed);

        let pre_payload = serde_json::json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-fail",
            "cwd": repo_cwd,
            "toolCall": {
                "id": "toolu_fail",
                "name": "run_command",
                "args": { "CommandLine": "touch foo" }
            }
        })
        .to_string();

        let out = run_antigravity_mutation_scope_from_payload_with_seams(
            &pre_payload,
            None::<&NoopLogger>,
            &resolve,
            &failing_seam,
            &allow_bash,
        )
        .await
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["decision"], "deny");
    }
}
