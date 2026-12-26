use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::{normalize_relative, EzpmConfig};

pub const DEFAULT_PROJECT_TEMPLATE: &str = "default.project.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RojoProjectSettings {
    pub project: PathBuf,
}

impl RojoProjectSettings {
    pub fn from_config(config: &EzpmConfig) -> Self {
        Self {
            project: config
                .rojo
                .as_ref()
                .and_then(|rojo| rojo.project.as_deref())
                .unwrap_or(DEFAULT_PROJECT_TEMPLATE)
                .into(),
        }
    }
}

pub fn serve_place_ids(project: &Path) -> Result<Vec<u64>> {
    let contents = std::fs::read_to_string(project)
        .with_context(|| format!("could not read {}", project.display()))?;
    let json: Value = serde_json::from_str(&contents)
        .with_context(|| format!("{} is not plain JSON", project.display()))?;
    Ok(json["servePlaceIds"]
        .as_array()
        .map(|ids| ids.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default())
}

fn generated_instance_path(alias_name: &str) -> Vec<&str> {
    match alias_name {
        "Client" => vec!["StarterPlayer", "StarterPlayerScripts", "Client"],
        "Server" => vec!["ServerScriptService", "Server"],
        "Shared" => vec!["ReplicatedStorage", "Shared"],
        _ => vec!["ReplicatedStorage", alias_name],
    }
}

pub fn is_within(path: &str, dir: &str) -> bool {
    let path = normalize_relative(path);
    let dir = normalize_relative(dir);
    path == dir
        || path
            .strip_prefix(&dir)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn insert_path(tree: &mut Map<String, Value>, instance_path: &[&str], source_path: &str) {
    let mut current = tree;
    for segment in &instance_path[..instance_path.len().saturating_sub(1)] {
        current = current
            .entry((*segment).to_string())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .expect("generated Rojo nodes are objects");
    }
    if let Some(last) = instance_path.last() {
        current.insert((*last).to_string(), json!({ "$path": source_path }));
    }
}

pub fn generate_rojo_project(
    project_name: &str,
    aliases: &HashMap<String, String>,
    source_root: &str,
) -> String {
    let mut tree = Map::new();
    tree.insert("$className".to_string(), json!("DataModel"));

    let source_root = normalize_relative(source_root);
    let mut source_aliases = aliases
        .iter()
        .map(|(name, path)| (name, path, normalize_relative(path)))
        .filter(|(_, _, dir)| *dir != source_root && is_within(dir, &source_root))
        .collect::<Vec<_>>();
    source_aliases.sort_by_key(|(name, ..)| *name);

    // Mapping a nested alias too would list its files twice, which the require fixer rejects.
    let mut seen = HashSet::new();
    source_aliases.retain(|(_, _, dir)| seen.insert(dir.clone()));
    for (name, path, dir) in &source_aliases {
        let nested = source_aliases
            .iter()
            .any(|(_, _, outer)| outer != dir && is_within(dir, outer));
        if !nested {
            insert_path(&mut tree, &generated_instance_path(name), path);
        }
    }

    let mut output = serde_json::to_string_pretty(&json!({
        "name": project_name,
        "tree": Value::Object(tree),
    }))
    .expect("generated Rojo project is serializable");
    output.push('\n');
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_project_maps_source_aliases_only() {
        let aliases = HashMap::from([
            ("Shared".to_string(), "src/shared/".to_string()),
            ("Packages".to_string(), "Packages/".to_string()),
        ]);
        let project: Value = serde_json::from_str(&generate_rojo_project("Game", &aliases, "src"))
            .expect("valid project");

        assert_eq!(
            project["tree"]["ReplicatedStorage"]["Shared"]["$path"],
            "src/shared/"
        );
        assert!(project["tree"]["ReplicatedStorage"]["Packages"].is_null());
    }

    #[test]
    fn generated_project_skips_nested_and_root_aliases() {
        let aliases = HashMap::from([
            ("Src".to_string(), "src/".to_string()),
            ("Shared".to_string(), "src/shared/".to_string()),
            (
                "Components".to_string(),
                "src/shared/components/".to_string(),
            ),
            ("Common".to_string(), "src/shared".to_string()),
        ]);
        let project: Value = serde_json::from_str(&generate_rojo_project("Game", &aliases, "src"))
            .expect("valid project");

        let storage = &project["tree"]["ReplicatedStorage"];
        assert_eq!(storage["Common"]["$path"], "src/shared");
        assert!(storage["Shared"].is_null(), "duplicate path maps once");
        assert!(storage["Components"].is_null());
        assert!(storage["Src"].is_null());
    }
}
