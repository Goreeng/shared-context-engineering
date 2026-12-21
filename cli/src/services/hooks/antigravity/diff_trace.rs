use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::services::agent_trace_db::repository::RepositoryAgentTraceDb;
use crate::services::agent_trace_db::{DiffTraceInsert, PAYLOAD_TYPE_PATCH};
use crate::services::mutation_trace::runtime::resolve_git_dir;

use super::super::runtime::{prefixed_diff_trace_session_id, ANTIGRAVITY_TOOL_NAME};
use super::conversation::resolve_model_from_transcript;
use super::{AntigravityHookEvent, EMPTY_HOOK_OUTPUT};

const BASELINE_DIR_NAME: &str = "antigravity-diff-baselines";
const META_EXISTED: &str = "existed";
const META_MISSING: &str = "missing";

pub(super) async fn handle_pre_tool_use(
    repository_root: &Path,
    event: &AntigravityHookEvent,
) -> Result<String> {
    let Some(baseline_key) = baseline_key_for_event(event) else {
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };
    let Some(raw_target_path) =
        extract_target_file_path(event.tool_call.as_ref().and_then(|c| c.args.as_ref()))
    else {
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };
    let Some(relative_path) =
        resolve_repo_relative_path(repository_root, event.cwd.as_deref(), raw_target_path)
    else {
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };

    let git_dir = resolve_git_dir(repository_root).await?;
    let target_file = repository_root.join(&relative_path);
    save_baseline(&git_dir, &baseline_key, &target_file)?;

    Ok(EMPTY_HOOK_OUTPUT.to_string())
}

pub(super) async fn handle<F, O>(
    repository_root: &Path,
    event: &AntigravityHookEvent,
    now: F,
    open_db: O,
) -> Result<String>
where
    F: FnOnce() -> Result<i64>,
    O: std::ops::AsyncFnOnce(&Path, &'static str) -> Result<RepositoryAgentTraceDb>,
{
    let baseline_key = baseline_key_for_event(event);
    let git_dir = resolve_git_dir(repository_root).await.ok();

    if event.error.as_deref().is_some_and(|e| !e.trim().is_empty()) {
        if let (Some(git_dir), Some(key)) = (git_dir.as_deref(), baseline_key.as_deref()) {
            cleanup_baseline(git_dir, key);
        }
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    }

    let Some(conversation_id) = event
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        if let (Some(git_dir), Some(key)) = (git_dir.as_deref(), baseline_key.as_deref()) {
            cleanup_baseline(git_dir, key);
        }
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };

    let Some(raw_target_path) =
        extract_target_file_path(event.tool_call.as_ref().and_then(|c| c.args.as_ref()))
    else {
        if let (Some(git_dir), Some(key)) = (git_dir.as_deref(), baseline_key.as_deref()) {
            cleanup_baseline(git_dir, key);
        }
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };

    let Some(relative_path) =
        resolve_repo_relative_path(repository_root, event.cwd.as_deref(), raw_target_path)
    else {
        if let (Some(git_dir), Some(key)) = (git_dir.as_deref(), baseline_key.as_deref()) {
            cleanup_baseline(git_dir, key);
        }
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    };

    // Only persist an isolated per-tool delta established from a PreToolUse baseline.
    let patch = match (git_dir.as_deref(), baseline_key.as_deref()) {
        (Some(git_dir), Some(key)) => {
            let captured =
                capture_patch_from_baseline(repository_root, git_dir, key, &relative_path)?;
            cleanup_baseline(git_dir, key);
            captured.unwrap_or_default()
        }
        _ => String::new(),
    };

    if patch.trim().is_empty() {
        return Ok(EMPTY_HOOK_OUTPUT.to_string());
    }

    let time_ms = now()?;
    let model_id = resolve_model_from_transcript(
        event.transcript_path.as_deref(),
        event.model_name.as_deref(),
    );
    let session_id = prefixed_diff_trace_session_id(ANTIGRAVITY_TOOL_NAME, conversation_id);

    let db = open_db(
        repository_root,
        "Failed to open Agent Trace DB for Antigravity diff-trace persistence.",
    )
    .await?;

    db.insert_diff_trace(DiffTraceInsert {
        time_ms,
        session_id: &session_id,
        patch: &patch,
        model_id: model_id.as_deref(),
        tool_name: ANTIGRAVITY_TOOL_NAME,
        tool_version: None,
        payload_type: PAYLOAD_TYPE_PATCH,
    })
    .await
    .context("Failed to insert Antigravity diff trace.")?;

    Ok(EMPTY_HOOK_OUTPUT.to_string())
}

pub(crate) fn extract_target_file_path(tool_args: Option<&serde_json::Value>) -> Option<&str> {
    let args = tool_args?;
    ["Path", "TargetFile", "path", "target_file"]
        .into_iter()
        .find_map(|key| args.get(key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|path| !path.is_empty())
}

fn baseline_key_for_event(event: &AntigravityHookEvent) -> Option<String> {
    let conversation_id = event
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let tool_id = event
        .tool_call
        .as_ref()
        .and_then(|c| c.id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| event.step_idx.map(|step| format!("step-{step}")))?;

    let mut hasher = Sha256::new();
    hasher.update(conversation_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(tool_id.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Some(hex)
}

fn baseline_paths(git_dir: &Path, key: &str) -> (PathBuf, PathBuf) {
    let dir = git_dir.join("sce").join(BASELINE_DIR_NAME);
    (
        dir.join(format!("{key}.meta")),
        dir.join(format!("{key}.before")),
    )
}

fn save_baseline(git_dir: &Path, key: &str, target_file: &Path) -> Result<()> {
    let (meta_path, before_path) = baseline_paths(git_dir, key);
    if let Some(parent) = meta_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "Failed to create Antigravity diff baseline dir '{}'",
                parent.display()
            )
        })?;
    }

    if target_file.is_file() {
        fs::copy(target_file, &before_path).with_context(|| {
            format!(
                "Failed to snapshot pre-edit baseline for '{}'",
                target_file.display()
            )
        })?;
        fs::write(&meta_path, META_EXISTED)?;
    } else {
        fs::write(&before_path, b"")?;
        fs::write(&meta_path, META_MISSING)?;
    }

    Ok(())
}

fn cleanup_baseline(git_dir: &Path, key: &str) {
    let (meta_path, before_path) = baseline_paths(git_dir, key);
    let _ = fs::remove_file(meta_path);
    let _ = fs::remove_file(before_path);
}

fn capture_patch_from_baseline(
    repository_root: &Path,
    git_dir: &Path,
    key: &str,
    relative_path: &Path,
) -> Result<Option<String>> {
    let (meta_path, before_path) = baseline_paths(git_dir, key);
    let Ok(meta) = fs::read_to_string(&meta_path) else {
        return Ok(None);
    };
    let after_path = repository_root.join(relative_path);
    if !after_path.is_file() {
        return Ok(Some(String::new()));
    }

    let existed = meta.trim() == META_EXISTED;
    let left_arg = if existed {
        before_path.as_path()
    } else {
        Path::new("/dev/null")
    };

    let output = Command::new("git")
        .args(["diff", "--no-color", "--no-index", "--"])
        .arg(left_arg)
        .arg(&after_path)
        .current_dir(repository_root)
        .output()
        .context("Failed to compute per-edit diff from Antigravity baseline.")?;

    if output.status.success() {
        return Ok(Some(String::new()));
    }
    if output.status.code() != Some(1) {
        return Ok(None);
    }

    let raw_patch = String::from_utf8_lossy(&output.stdout);
    let rel_str = relative_path.to_string_lossy().replace('\\', "/");
    Ok(Some(normalize_no_index_patch(
        &raw_patch, &rel_str, existed,
    )))
}

fn normalize_no_index_patch(raw_patch: &str, rel_path: &str, existed: bool) -> String {
    let mut normalized = String::with_capacity(raw_patch.len());
    let mut in_hunk = false;
    for line in raw_patch.split_inclusive('\n') {
        if in_hunk {
            normalized.push_str(line);
        } else if line.starts_with("@@ ") {
            in_hunk = true;
            normalized.push_str(line);
        } else if line.starts_with("diff --git ") {
            let _ = writeln!(normalized, "diff --git a/{rel_path} b/{rel_path}");
        } else if line.starts_with("--- ") {
            if existed {
                let _ = writeln!(normalized, "--- a/{rel_path}");
            } else {
                normalized.push_str("--- /dev/null\n");
            }
        } else if line.starts_with("+++ ") {
            let _ = writeln!(normalized, "+++ b/{rel_path}");
        } else {
            normalized.push_str(line);
        }
    }
    normalized
}

fn resolve_repo_relative_path(
    repository_root: &Path,
    cwd: Option<&str>,
    raw_path: &str,
) -> Option<PathBuf> {
    let canonical_root = fs::canonicalize(repository_root).ok()?;
    let candidate = Path::new(raw_path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else if let Some(cwd) = cwd.map(str::trim).filter(|c| !c.is_empty()) {
        Path::new(cwd).join(candidate)
    } else {
        repository_root.join(candidate)
    };

    if let Ok(canonical_target) = fs::canonicalize(&joined) {
        let rel = canonical_target.strip_prefix(&canonical_root).ok()?;
        return (!rel.as_os_str().is_empty()).then(|| rel.to_path_buf());
    }

    // For not-yet-created files, walk up to the deepest existing entry (using
    // symlink_metadata so dangling symlinks are not treated as missing) and
    // verify canonical containment while rejecting traversal in the tail.
    let mut tail_components = Vec::new();
    let mut probe = joined.as_path();
    while fs::symlink_metadata(probe).is_err() {
        let name = probe.file_name()?;
        if name == ".." || name == "." {
            return None;
        }
        tail_components.push(name.to_os_string());
        probe = probe.parent()?;
    }

    let canonical_ancestor = fs::canonicalize(probe).ok()?;
    let mut relative = canonical_ancestor
        .strip_prefix(&canonical_root)
        .ok()?
        .to_path_buf();
    for segment in tail_components.into_iter().rev() {
        let segment_path = Path::new(&segment);
        if segment_path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            return None;
        }
        relative.push(segment);
    }

    (!relative.as_os_str().is_empty()).then_some(relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn baseline_diff_isolates_edit_delta_on_dirty_file_and_repeated_edits() {
        let dir = TempDir::new().unwrap();
        let repo = dir.path();
        let git_dir = repo.join(".git");
        fs::create_dir_all(&git_dir).unwrap();

        let target = repo.join("notes.txt");
        fs::write(&target, "line1\nuser-dirty-line\nline3\n").unwrap();

        save_baseline(&git_dir, "edit-1", &target).unwrap();
        fs::write(&target, "line1\nuser-dirty-line\nline3\nagent-edit-1\n").unwrap();

        let patch_1 = capture_patch_from_baseline(repo, &git_dir, "edit-1", Path::new("notes.txt"))
            .unwrap()
            .unwrap();
        cleanup_baseline(&git_dir, "edit-1");

        assert!(patch_1.contains("--- a/notes.txt"));
        assert!(patch_1.contains("+++ b/notes.txt"));
        assert!(patch_1.contains("+agent-edit-1"));
        assert!(!patch_1.contains("+user-dirty-line"));

        save_baseline(&git_dir, "edit-2", &target).unwrap();
        fs::write(
            &target,
            "line1\nuser-dirty-line\nline3\nagent-edit-1\nagent-edit-2\n",
        )
        .unwrap();

        let patch_2 = capture_patch_from_baseline(repo, &git_dir, "edit-2", Path::new("notes.txt"))
            .unwrap()
            .unwrap();
        cleanup_baseline(&git_dir, "edit-2");

        assert!(patch_2.contains("+agent-edit-2"));
        assert!(!patch_2.contains("+agent-edit-1"));
        assert!(!patch_2.contains("+user-dirty-line"));
    }

    #[test]
    fn baseline_diff_handles_newly_created_file() {
        let dir = TempDir::new().unwrap();
        let repo = dir.path();
        let git_dir = repo.join(".git");
        fs::create_dir_all(&git_dir).unwrap();

        let target = repo.join("brand_new.txt");
        save_baseline(&git_dir, "create-1", &target).unwrap();
        fs::write(&target, "fresh content\n").unwrap();

        let patch =
            capture_patch_from_baseline(repo, &git_dir, "create-1", Path::new("brand_new.txt"))
                .unwrap()
                .unwrap();
        cleanup_baseline(&git_dir, "create-1");

        assert!(patch.contains("--- /dev/null"));
        assert!(patch.contains("+++ b/brand_new.txt"));
        assert!(patch.contains("+fresh content"));
    }

    #[test]
    fn normalize_patch_preserves_hunk_lines_starting_with_dashes_or_pluses() {
        let raw = "\
diff --git a/tmp/before b/repo/doc.md
index 111..222 100644
--- a/tmp/before
+++ b/repo/doc.md
@@ -1,2 +1,2 @@
--- old divider
+++ new divider
";
        let normalized = normalize_no_index_patch(raw, "doc.md", true);
        assert!(normalized.contains("diff --git a/doc.md b/doc.md\n"));
        assert!(normalized.contains("--- a/doc.md\n"));
        assert!(normalized.contains("+++ b/doc.md\n"));
        assert!(normalized.contains("--- old divider\n"));
        assert!(normalized.contains("+++ new divider\n"));
    }

    #[test]
    fn normalize_patch_preserves_crlf_hunk_line_endings() {
        let raw = "diff --git a/tmp/before b/repo/win.txt\nindex 111..222 100644\n--- a/tmp/before\n+++ b/repo/win.txt\n@@ -1 +1 @@\n-old\r\n+new\r\n";
        let normalized = normalize_no_index_patch(raw, "win.txt", true);
        assert!(normalized.contains("-old\r\n+new\r\n"));
    }

    #[test]
    fn resolve_repo_relative_path_rejects_traversal_and_symlink_escapes() {
        let outer = TempDir::new().unwrap();
        let repo = outer.path().join("repo");
        let outside = outer.path().join("outside");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();

        // Direct traversal via `..` must be rejected even if prefixed with repo path.
        let traversal = repo.join("../outside/secret.txt");
        assert!(resolve_repo_relative_path(&repo, None, &traversal.to_string_lossy()).is_none());

        // Non-existent file traversal via `..` must also be rejected.
        let new_traversal = repo.join("../outside/new.txt");
        assert!(
            resolve_repo_relative_path(&repo, None, &new_traversal.to_string_lossy()).is_none()
        );

        // Symlink inside repo pointing outside must be rejected.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, repo.join("escape")).unwrap();
            let escaped = repo.join("escape/secret.txt");
            assert!(resolve_repo_relative_path(&repo, None, &escaped.to_string_lossy()).is_none());
            let escaped_new = repo.join("escape/new.txt");
            assert!(
                resolve_repo_relative_path(&repo, None, &escaped_new.to_string_lossy()).is_none()
            );

            // Dangling symlink pointing outside the repository must also be rejected.
            std::os::unix::fs::symlink(outside.join("dangling-target.txt"), repo.join("dangling"))
                .unwrap();
            let dangling_path = repo.join("dangling");
            assert!(
                resolve_repo_relative_path(&repo, None, &dangling_path.to_string_lossy()).is_none()
            );
        }

        // Valid new file inside repo resolves cleanly.
        let valid_new = repo.join("subdir/new.txt");
        assert_eq!(
            resolve_repo_relative_path(&repo, None, &valid_new.to_string_lossy()),
            Some(PathBuf::from("subdir/new.txt"))
        );
    }
}
