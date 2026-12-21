use std::path::Path;

use crate::services::hooks::mutation_scope_health::{
    MutationScopeAdapterHealth, MutationScopeHealthStatus,
};
use crate::services::mutation_trace::types::ActorKind;

use super::state::{self, RecoveryState};

pub(crate) async fn classify_health(git_dir: &Path) -> MutationScopeAdapterHealth {
    let state = match state::read_state(git_dir).await {
        Ok(state) => state,
        Err(error) => {
            return MutationScopeAdapterHealth::new(
                ActorKind::Antigravity,
                MutationScopeHealthStatus::Invalid,
                "Antigravity mutation-scope state file could not be read or parsed.",
            )
            .with_detail(error.to_string());
        }
    };

    match state.recovery {
        RecoveryState::Clear => MutationScopeAdapterHealth::new(
            ActorKind::Antigravity,
            MutationScopeHealthStatus::Healthy,
            "No persisted recovery condition blocks mutation-capable admission.",
        ),
        RecoveryState::Pending { .. } if state.attempts.is_empty() => {
            MutationScopeAdapterHealth::new(
                ActorKind::Antigravity,
                MutationScopeHealthStatus::Recovering,
                "Recovery is pending with no unresolved attempts; the next tracked PreToolUse call claims and completes the flush automatically.",
            )
        }
        RecoveryState::Pending { .. } => MutationScopeAdapterHealth::new(
            ActorKind::Antigravity,
            MutationScopeHealthStatus::Recovering,
            "Recovery is pending with unresolved attempts; Stop cleanup or manual intervention will clear the remaining attempts.",
        ),
        RecoveryState::Flushing { .. } if state.attempts.is_empty() => {
            MutationScopeAdapterHealth::new(
                ActorKind::Antigravity,
                MutationScopeHealthStatus::Recovering,
                "A recovery flush is in progress; an orphaned flush is reclaimed and retried automatically on the next tracked PreToolUse boundary.",
            )
        }
        RecoveryState::Flushing { .. } => MutationScopeAdapterHealth::new(
            ActorKind::Antigravity,
            MutationScopeHealthStatus::Invalid,
            "Persisted state has a recovery flush in progress with unresolved attempts outstanding.",
        ),
    }
}
