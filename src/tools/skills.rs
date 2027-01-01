//! Explicit Skill activation and package-resource tools.

use super::ToolHandler;
use crate::model::ToolSpec;
use crate::skills::SkillTurnState;

const ACTIVATE_DESCRIPTION: &str = "Load one Skill from the current catalog snapshot (complete SKILL.md limit: 64 KiB; combined loaded Skill content limit: 256 KiB per turn). The instructions become available on the next provider request in this turn; the tool result contains only an acknowledgement.";
const RESOURCE_DESCRIPTION: &str = "Load one normalized relative text resource of at most 64 KiB from an already activated Skill (combined loaded Skill content limit: 256 KiB per turn). Its content becomes available on the next provider request in this turn; the tool result contains only an acknowledgement.";

/// Checks the form of the required `snapshot_id`, not its value. Each turn has
/// a new id, and a model copies the old one from its earlier calls in the
/// conversation; the name selects from the current catalog either way.
fn require_snapshot_id(tool: &str, input: &serde_json::Value) -> Result<(), String> {
    if input["snapshot_id"].is_string() {
        Ok(())
    } else {
        Err(format!("{tool}: `snapshot_id` must be a string"))
    }
}

pub(crate) struct ActivateSkillTool {
    state: SkillTurnState,
}

impl ActivateSkillTool {
    pub(crate) fn new(state: SkillTurnState) -> Self {
        Self { state }
    }

    pub(crate) fn spec() -> ToolSpec {
        ToolSpec::new(
            "activate_skill",
            ACTIVATE_DESCRIPTION,
            serde_json::json!({
                "type": "object",
                "properties": {
                    "snapshot_id": {
                        "type": "string",
                        "description": "The snapshot_id shown in the current Skills catalog"
                    },
                    "name": {
                        "type": "string",
                        "description": "The exact Skill name from the current catalog"
                    }
                },
                "required": ["snapshot_id", "name"]
            }),
        )
    }
}

impl ToolHandler for ActivateSkillTool {
    fn call(&self, input: &serde_json::Value) -> Result<String, String> {
        require_snapshot_id("activate_skill", input)?;
        let name = input["name"]
            .as_str()
            .ok_or("activate_skill: `name` must be a string")?;
        let result = self.state.activate(name);
        match &result {
            Ok(_) => eprintln!("skills activation: loaded '{name}' for this turn"),
            Err(error) => eprintln!("skills activation failed: {error}"),
        }
        result
    }
}

pub(crate) struct ReadSkillResourceTool {
    state: SkillTurnState,
}

impl ReadSkillResourceTool {
    pub(crate) fn new(state: SkillTurnState) -> Self {
        Self { state }
    }

    pub(crate) fn spec() -> ToolSpec {
        ToolSpec::new(
            "read_skill_resource",
            RESOURCE_DESCRIPTION,
            serde_json::json!({
                "type": "object",
                "properties": {
                    "snapshot_id": {
                        "type": "string",
                        "description": "The snapshot_id shown in the current Skills catalog"
                    },
                    "name": {
                        "type": "string",
                        "description": "The exact Skill name from the current catalog"
                    },
                    "relative_path": {
                        "type": "string",
                        "description": "A normalized relative text path inside the selected Skill package"
                    }
                },
                "required": ["snapshot_id", "name", "relative_path"]
            }),
        )
    }
}

impl ToolHandler for ReadSkillResourceTool {
    fn call(&self, input: &serde_json::Value) -> Result<String, String> {
        require_snapshot_id("read_skill_resource", input)?;
        let name = input["name"]
            .as_str()
            .ok_or("read_skill_resource: `name` must be a string")?;
        let relative_path = input["relative_path"]
            .as_str()
            .ok_or("read_skill_resource: `relative_path` must be a string")?;
        let result = self.state.read_resource(name, relative_path);
        match &result {
            Ok(_) => eprintln!("skills resource: loaded for '{name}' in this turn"),
            Err(error) => eprintln!("skills resource failed: {error}"),
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{SkillCatalog, discover_skill_catalog};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn workspace(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("leg-{label}-{}-{stamp}", std::process::id()))
    }

    fn write_skill(cwd: &Path, name: &str, body: &str) -> PathBuf {
        let package = cwd.join(".agents/skills").join(name);
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: A useful Skill.\n---\n{body}"),
        )
        .unwrap();
        package
    }

    fn begin_turn(state: &SkillTurnState, cwd: &Path) -> SkillCatalog {
        let catalog = discover_skill_catalog(cwd, None, None, usize::MAX);
        state.use_catalog_for_next_turn(catalog.clone());
        state.begin_turn();
        catalog
    }

    #[test]
    fn an_id_of_an_earlier_turn_keeps_every_other_refusal() {
        let cwd = workspace("skill-old-id");
        let writer = write_skill(&cwd, "writer", "writer body");
        fs::write(writer.join("guide.md"), "GUIDE_MARKER").unwrap();
        let removed = write_skill(&cwd, "removed", "removed body");
        let state = SkillTurnState::new(None);
        let activate = ActivateSkillTool::new(state.clone());
        let read = ReadSkillResourceTool::new(state.clone());
        let select = |id: &str, name: &str| serde_json::json!({"snapshot_id": id, "name": name});
        let guide = |id: &str| {
            serde_json::json!({
                "snapshot_id": id, "name": "writer", "relative_path": "guide.md"
            })
        };

        let old = begin_turn(&state, &cwd).snapshot_id;
        activate.call(&select(&old, "writer")).unwrap();
        activate.call(&select(&old, "removed")).unwrap();
        fs::remove_dir_all(removed).unwrap();
        let current = begin_turn(&state, &cwd).snapshot_id;
        assert_ne!(old, current);

        for id in [&old, &current] {
            let error = activate.call(&select(id, "removed")).unwrap_err();
            assert!(error.contains("not in the current catalog"), "{error}");
            let error = read.call(&guide(id)).unwrap_err();
            assert!(error.contains("activate the Skill in this turn"), "{error}");
        }

        activate.call(&select(&old, "writer")).unwrap();
        read.call(&guide(&old)).unwrap();
        assert!(state.compose_prompt(None).unwrap().contains("GUIDE_MARKER"));

        write_skill(&cwd, "writer", "a body written after the catalog");
        for error in [
            activate.call(&select(&old, "writer")).unwrap_err(),
            read.call(&guide(&old)).unwrap_err(),
        ] {
            assert!(error.contains("changed after catalog discovery"), "{error}");
        }

        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn the_snapshot_id_stays_a_required_string() {
        let state = SkillTurnState::new(None);
        for input in [
            serde_json::json!({"name": "writer", "relative_path": "guide.md"}),
            serde_json::json!({"snapshot_id": 1, "name": "writer", "relative_path": "guide.md"}),
        ] {
            for error in [
                ActivateSkillTool::new(state.clone()).call(&input),
                ReadSkillResourceTool::new(state.clone()).call(&input),
            ] {
                assert!(
                    error
                        .unwrap_err()
                        .contains("`snapshot_id` must be a string")
                );
            }
        }
    }
}
