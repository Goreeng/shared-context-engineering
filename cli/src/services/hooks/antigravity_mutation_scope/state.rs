use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

use crate::services::hooks::mutation_scope_lock::AdapterLockSpec;

use super::{format_antigravity_scope_id, AttemptKey};

const SCE_STATE_DIR: &str = "sce";
const ADAPTER_STATE_FILE: &str = "antigravity-mutation-scope-state.json";

pub(crate) const STATE_LOCK: AdapterLockSpec =
    AdapterLockSpec::state("antigravity-mutation-scope-state.lock");
pub(crate) const BOUNDARY_LOCK: AdapterLockSpec =
    AdapterLockSpec::boundary("antigravity-mutation-scope-boundary.lock");

const ADAPTER_STATE_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AttemptPhase {
    PendingStart,
    Active,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(crate) enum RecoveryState {
    #[default]
    Clear,
    Pending {
        generation: u64,
    },
    Flushing {
        generation: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct AdapterAttempt {
    pub attempt_seq: u64,
    pub scope_id: String,
    pub session_id: String,
    pub tool_use_id: String,
    pub tool_name: String,
    pub phase: AttemptPhase,
}

impl AdapterAttempt {
    pub(crate) fn matches_key(&self, key: &AttemptKey) -> bool {
        self.session_id == key.session_id && self.tool_use_id == key.tool_use_id
    }
}

fn default_recovery_generation() -> u64 {
    1
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct AdapterState {
    pub version: u32,
    pub next_attempt_seq: u64,
    #[serde(default = "default_recovery_generation")]
    pub next_recovery_generation: u64,
    #[serde(default)]
    pub recovery: RecoveryState,
    pub attempts: Vec<AdapterAttempt>,
}

impl Default for AdapterState {
    fn default() -> Self {
        Self {
            version: ADAPTER_STATE_VERSION,
            next_attempt_seq: 1,
            next_recovery_generation: default_recovery_generation(),
            recovery: RecoveryState::Clear,
            attempts: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AllocatedAttempt {
    pub attempt: AdapterAttempt,
    pub reused: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AdmitDecision {
    Admitted(AllocatedAttempt),
    RecoveryBlocked,
    UncertainAttemptBlocked,
    FlushClaimed { generation: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RecoveryFlushCompletion {
    Cleared,
    Superseded,
}

pub(crate) fn adapter_state_dir(git_dir: &Path) -> PathBuf {
    git_dir.join(SCE_STATE_DIR)
}

pub(crate) fn state_path(git_dir: &Path) -> PathBuf {
    adapter_state_dir(git_dir).join(ADAPTER_STATE_FILE)
}

pub(crate) async fn read_state(git_dir: &Path) -> Result<AdapterState> {
    let git_dir = git_dir.to_owned();
    tokio::task::spawn_blocking(move || read_state_sync(&git_dir))
        .await
        .context("Antigravity adapter state read worker failed")?
}

fn read_state_sync(git_dir: &Path) -> Result<AdapterState> {
    let path = state_path(git_dir);
    if !path.exists() {
        return Ok(AdapterState::default());
    }

    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read adapter state '{}'", path.display()))?;
    parse_adapter_state(&content, &path)
}

fn parse_adapter_state(content: &str, path: &Path) -> Result<AdapterState> {
    let state: AdapterState = serde_json::from_str(content)
        .with_context(|| format!("Adapter state file '{}' is malformed", path.display()))?;
    if state.version != ADAPTER_STATE_VERSION {
        return Err(anyhow!(
            "Adapter state file '{}' has unsupported version {} (expected {})",
            path.display(),
            state.version,
            ADAPTER_STATE_VERSION
        ));
    }
    Ok(state)
}

fn write_state_durably_sync(git_dir: &Path, state: &AdapterState) -> Result<()> {
    let dir = adapter_state_dir(git_dir);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create adapter state dir '{}'", dir.display()))?;

    let target = state_path(git_dir);
    let tmp = dir.join(format!(
        "{ADAPTER_STATE_FILE}.tmp.{}.{}",
        std::process::id(),
        state.next_attempt_seq
    ));
    let payload = serde_json::to_vec_pretty(state)
        .context("Failed to serialize Antigravity mutation-scope state")?;

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)
        .with_context(|| format!("Failed to create temp state file '{}'", tmp.display()))?;
    file.write_all(&payload)?;
    file.sync_all()?;
    drop(file);

    std::fs::rename(&tmp, &target).with_context(|| {
        format!(
            "Failed to atomically replace adapter state '{}'",
            target.display()
        )
    })
}

async fn mutate_state<T, F>(git_dir: &Path, mutator: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut AdapterState) -> Result<T> + Send + 'static,
{
    let state_dir = adapter_state_dir(git_dir);
    let git_dir_owned = git_dir.to_owned();
    STATE_LOCK
        .run_locked_blocking(&state_dir, move || {
            let mut state = read_state_sync(&git_dir_owned)?;
            let output = mutator(&mut state)?;
            write_state_durably_sync(&git_dir_owned, &state)?;
            Ok(output)
        })
        .await
}

pub(crate) async fn normalize_recovery_after_boundary_lock_acquired(git_dir: &Path) -> Result<()> {
    mutate_state(git_dir, |state| {
        if let RecoveryState::Flushing { generation } = state.recovery {
            state.recovery = RecoveryState::Pending { generation };
        }
        Ok(())
    })
    .await
}

pub(crate) async fn admit_tracked_attempt(
    git_dir: &Path,
    key: &AttemptKey,
    tool_name: &str,
) -> Result<AdmitDecision> {
    let key = key.clone();
    let tool_name = tool_name.to_string();
    mutate_state(git_dir, move |state| {
        if let Some(existing) = state.attempts.iter().find(|a| a.matches_key(&key)) {
            return Ok(match existing.phase {
                AttemptPhase::Active => AdmitDecision::Admitted(AllocatedAttempt {
                    attempt: existing.clone(),
                    reused: true,
                }),
                AttemptPhase::PendingStart => AdmitDecision::UncertainAttemptBlocked,
            });
        }

        match state.recovery {
            RecoveryState::Clear => {
                let attempt_seq = state.next_attempt_seq;
                state.next_attempt_seq = state.next_attempt_seq.saturating_add(1);
                let scope_id = format_antigravity_scope_id(attempt_seq, &key);
                let attempt = AdapterAttempt {
                    attempt_seq,
                    scope_id,
                    session_id: key.session_id,
                    tool_use_id: key.tool_use_id,
                    tool_name,
                    phase: AttemptPhase::PendingStart,
                };
                state.attempts.push(attempt.clone());
                Ok(AdmitDecision::Admitted(AllocatedAttempt {
                    attempt,
                    reused: false,
                }))
            }
            RecoveryState::Pending { generation } if state.attempts.is_empty() => {
                state.recovery = RecoveryState::Flushing { generation };
                Ok(AdmitDecision::FlushClaimed { generation })
            }
            RecoveryState::Pending { .. } | RecoveryState::Flushing { .. } => {
                Ok(AdmitDecision::RecoveryBlocked)
            }
        }
    })
    .await
}

pub(crate) async fn mark_active(git_dir: &Path, key: &AttemptKey) -> Result<()> {
    let key = key.clone();
    mutate_state(git_dir, move |state| {
        if let Some(attempt) = state.attempts.iter_mut().find(|a| a.matches_key(&key)) {
            attempt.phase = AttemptPhase::Active;
        }
        Ok(())
    })
    .await
}

pub(crate) async fn remove_attempt(
    git_dir: &Path,
    key: &AttemptKey,
) -> Result<Option<AdapterAttempt>> {
    let key = key.clone();
    mutate_state(git_dir, move |state| {
        let Some(pos) = state.attempts.iter().position(|a| a.matches_key(&key)) else {
            return Ok(None);
        };
        Ok(Some(state.attempts.remove(pos)))
    })
    .await
}

pub(crate) async fn mark_recovery_pending(git_dir: &Path) -> Result<u64> {
    mutate_state(git_dir, |state| {
        let generation = state.next_recovery_generation;
        state.next_recovery_generation = state.next_recovery_generation.saturating_add(1);
        state.recovery = RecoveryState::Pending { generation };
        Ok(generation)
    })
    .await
}

pub(crate) async fn complete_recovery_flush(
    git_dir: &Path,
    generation: u64,
) -> Result<RecoveryFlushCompletion> {
    mutate_state(git_dir, move |state| {
        if state.recovery == (RecoveryState::Flushing { generation }) {
            state.recovery = RecoveryState::Clear;
            Ok(RecoveryFlushCompletion::Cleared)
        } else {
            Ok(RecoveryFlushCompletion::Superseded)
        }
    })
    .await
}

pub(crate) async fn relinquish_recovery_flush(git_dir: &Path, generation: u64) -> Result<()> {
    mutate_state(git_dir, move |state| {
        if state.recovery == (RecoveryState::Flushing { generation }) {
            state.recovery = RecoveryState::Pending { generation };
        }
        Ok(())
    })
    .await
}
