use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};

pub(crate) const SCE_HOOK_ENTRY_KEY: &str = "sce";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AntigravityHooksHealth {
    Healthy,
    InvalidJson(String),
    InvalidRoot,
    MissingSceEntry,
    DriftedSceEntry,
}

fn parse_embedded_sce_entry(embedded_bytes: &[u8]) -> Result<Value> {
    let embedded: Value = serde_json::from_slice(embedded_bytes)
        .context("Embedded Antigravity hooks.json is not valid JSON")?;
    let Some(object) = embedded.as_object() else {
        bail!("Embedded Antigravity hooks.json root must be a JSON object");
    };
    object
        .get(SCE_HOOK_ENTRY_KEY)
        .cloned()
        .context("Embedded Antigravity hooks.json is missing the 'sce' top-level hook entry")
}

pub(crate) fn merge_or_create(
    existing_bytes: Option<&[u8]>,
    embedded_bytes: &[u8],
    display_path: &str,
) -> Result<Vec<u8>> {
    let sce_entry = parse_embedded_sce_entry(embedded_bytes)?;

    let mut root: Map<String, Value> = match existing_bytes {
        None => Map::new(),
        Some(bytes) => {
            let parsed: Value = serde_json::from_slice(bytes).with_context(|| {
                format!("Existing Antigravity hooks file '{display_path}' is not valid JSON")
            })?;
            match parsed {
                Value::Object(map) => map,
                _ => bail!(
                    "Existing Antigravity hooks file '{display_path}' must contain a top-level JSON object"
                ),
            }
        }
    };

    root.insert(SCE_HOOK_ENTRY_KEY.to_string(), sce_entry);

    let mut serialized = serde_json::to_vec_pretty(&Value::Object(root))
        .context("Failed to serialize merged Antigravity hooks.json")?;
    serialized.push(b'\n');
    Ok(serialized)
}

pub(crate) fn has_sce_hook_entry(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|value| {
            value
                .as_object()
                .map(|map| map.contains_key(SCE_HOOK_ENTRY_KEY))
        })
        .unwrap_or(false)
}

pub(crate) fn inspect_hooks_json(
    existing_bytes: &[u8],
    embedded_bytes: &[u8],
) -> AntigravityHooksHealth {
    let Ok(expected_sce) = parse_embedded_sce_entry(embedded_bytes) else {
        return AntigravityHooksHealth::InvalidJson(String::from(
            "embedded Antigravity hooks.json is invalid",
        ));
    };

    let parsed: Value = match serde_json::from_slice(existing_bytes) {
        Ok(value) => value,
        Err(error) => return AntigravityHooksHealth::InvalidJson(error.to_string()),
    };

    let Some(object) = parsed.as_object() else {
        return AntigravityHooksHealth::InvalidRoot;
    };

    match object.get(SCE_HOOK_ENTRY_KEY) {
        None => AntigravityHooksHealth::MissingSceEntry,
        Some(actual) if actual == &expected_sce => AntigravityHooksHealth::Healthy,
        Some(_) => AntigravityHooksHealth::DriftedSceEntry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_EMBEDDED: &[u8] = br#"{
  "sce": {
    "PreInvocation": [
      {
        "type": "command",
        "command": "echo pre-invocation",
        "timeout": 5
      }
    ],
    "Stop": [
      {
        "type": "command",
        "command": "echo stop",
        "timeout": 5
      }
    ]
  }
}
"#;

    #[test]
    fn creates_hooks_json_when_missing() {
        let merged = merge_or_create(None, SAMPLE_EMBEDDED, ".agents/hooks.json").unwrap();
        assert_eq!(
            inspect_hooks_json(&merged, SAMPLE_EMBEDDED),
            AntigravityHooksHealth::Healthy
        );
    }

    #[test]
    fn merges_sce_entry_without_clobbering_user_hooks() {
        let existing = br#"{
  "my-linter": {
    "PostToolUse": [
      {
        "matcher": "edit_file",
        "hooks": [{ "type": "command", "command": "./lint.sh" }]
      }
    ]
  },
  "sce": {
    "Stop": []
  }
}"#;
        let merged =
            merge_or_create(Some(existing), SAMPLE_EMBEDDED, ".agents/hooks.json").unwrap();
        let parsed: Value = serde_json::from_slice(&merged).unwrap();
        assert!(parsed.get("my-linter").is_some());
        assert_eq!(
            inspect_hooks_json(&merged, SAMPLE_EMBEDDED),
            AntigravityHooksHealth::Healthy
        );
    }

    #[test]
    fn detects_missing_and_drifted_sce_entries() {
        assert_eq!(
            inspect_hooks_json(br#"{"user-only":{}}"#, SAMPLE_EMBEDDED),
            AntigravityHooksHealth::MissingSceEntry
        );
        assert_eq!(
            inspect_hooks_json(br#"{"sce":{"Stop":[]}}"#, SAMPLE_EMBEDDED),
            AntigravityHooksHealth::DriftedSceEntry
        );
        assert_eq!(
            inspect_hooks_json(br"[]", SAMPLE_EMBEDDED),
            AntigravityHooksHealth::InvalidRoot
        );
        assert!(matches!(
            inspect_hooks_json(br"not json", SAMPLE_EMBEDDED),
            AntigravityHooksHealth::InvalidJson(_)
        ));
        assert!(!has_sce_hook_entry(br#"{"user-only":{}}"#));
        assert!(has_sce_hook_entry(SAMPLE_EMBEDDED));
        assert!(!has_sce_hook_entry(br"not json"));
    }

    #[test]
    fn codex_and_antigravity_shared_skills_are_byte_identical() {
        use crate::services::setup::{
            iter_embedded_assets_for_setup_target_with_selection, ConcreteSetupTarget,
        };
        use std::collections::BTreeMap;

        let selected: &[&str] = &["audit-context"];
        let codex_skills: BTreeMap<&str, &[u8]> =
            iter_embedded_assets_for_setup_target_with_selection(
                ConcreteSetupTarget::Codex,
                selected,
            )
            .filter(|asset| asset.relative_path.starts_with(".agents/skills/"))
            .map(|asset| (asset.relative_path, asset.bytes))
            .collect();

        let antigravity_assets: Vec<_> = iter_embedded_assets_for_setup_target_with_selection(
            ConcreteSetupTarget::Antigravity,
            selected,
        )
        .collect();

        assert!(antigravity_assets
            .iter()
            .any(|asset| asset.relative_path == ".agents/hooks.json"));
        assert!(antigravity_assets.iter().any(|asset| {
            asset.relative_path == ".agents/hooks/run-sce-or-show-install-guidance.sh"
        }));

        for asset in antigravity_assets
            .iter()
            .filter(|asset| asset.relative_path.starts_with(".agents/skills/"))
        {
            let codex_bytes = codex_skills.get(asset.relative_path).unwrap_or_else(|| {
                panic!("missing shared skill in Codex: {}", asset.relative_path)
            });
            assert_eq!(
                asset.bytes, *codex_bytes,
                "shared skill '{}' must be byte-identical between Codex and Antigravity",
                asset.relative_path
            );
        }
    }
}
