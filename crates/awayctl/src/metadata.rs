use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_HELD_JSON_PATH: &str = "/var/lib/virtax/worker/held.json";

#[derive(Debug, Error)]
pub enum MetadataError {
    #[error("failed to parse held.json '{path}': {source}")]
    Parse {
        path: String,
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldRegionMeta {
    pub name: String,
    #[serde(default)]
    pub at: u64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub own: String,
    #[serde(default)]
    pub under: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineHeldMeta {
    #[serde(default)]
    pub regions: Vec<HeldRegionMeta>,
    #[serde(default)]
    pub volumes: Vec<serde_json::Value>,
    #[serde(default)]
    pub served: Vec<serde_json::Value>,
}

/// Parsed contents of `/var/lib/virtax/worker/held.json` indexed by machine ID and region name.
#[derive(Clone, Debug, Default)]
pub struct HeldMetadata {
    pub machines: BTreeMap<String, MachineHeldMeta>,
    pub region_index: BTreeMap<String, (String, HeldRegionMeta)>,
}

impl HeldMetadata {
    pub fn from_machines(machines: BTreeMap<String, MachineHeldMeta>) -> Self {
        let mut region_index = BTreeMap::new();
        for (machine_id, meta) in &machines {
            for region in &meta.regions {
                if !region.name.is_empty() {
                    region_index.insert(region.name.clone(), (machine_id.clone(), region.clone()));
                }
            }
        }
        Self {
            machines,
            region_index,
        }
    }

    pub fn lookup_region(&self, region_name: &str) -> Option<(&str, &HeldRegionMeta)> {
        self.region_index
            .get(region_name)
            .map(|(mch, meta)| (mch.as_str(), meta))
    }

    pub fn is_empty(&self) -> bool {
        self.machines.is_empty()
    }
}

/// Build the canonical deduplicated layer stack (`own` + `under[]`) for a kernel region.
/// Returns `(machine_id, mapped_in_metadata, layers)`.
pub fn build_layer_stack(
    region_name: &str,
    own_layer: &str,
    meta: &HeldMetadata,
) -> (String, bool, Vec<String>) {
    let mut stack = Vec::new();
    let mut seen = BTreeSet::new();

    if let Some((machine_id, reg_meta)) = meta.lookup_region(region_name) {
        if !own_layer.is_empty() && seen.insert(own_layer.to_string()) {
            stack.push(own_layer.to_string());
        }
        if !reg_meta.own.is_empty() && seen.insert(reg_meta.own.clone()) {
            stack.push(reg_meta.own.clone());
        }
        for anc in &reg_meta.under {
            if !anc.is_empty() && seen.insert(anc.clone()) {
                stack.push(anc.clone());
            }
        }
        (machine_id.to_string(), true, stack)
    } else {
        if !own_layer.is_empty() {
            stack.push(own_layer.to_string());
        }
        ("unmapped".to_string(), false, stack)
    }
}

/// Parse `held.json` content mapping `mch_*` IDs to their held regions.
pub fn parse_held_json(json_str: &str, path_hint: &str) -> Result<HeldMetadata, MetadataError> {
    let machines: BTreeMap<String, MachineHeldMeta> =
        serde_json::from_str(json_str).map_err(|source| MetadataError::Parse {
            path: path_hint.to_string(),
            source,
        })?;
    Ok(HeldMetadata::from_machines(machines))
}

/// Load `held.json` from disk. If the file does not exist, returns an empty map and a warning string.
pub fn load_held_json_or_empty(path: &Path) -> (HeldMetadata, Option<String>) {
    let path_str = path.display().to_string();
    match fs::read_to_string(path) {
        Ok(content) => match parse_held_json(&content, &path_str) {
            Ok(meta) => (meta, None),
            Err(err) => (HeldMetadata::default(), Some(err.to_string())),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
            HeldMetadata::default(),
            Some(format!(
                "held.json not found at {path_str}; displaying regions as unmapped"
            )),
        ),
        Err(err) => (
            HeldMetadata::default(),
            Some(format!(
                "unable to read held.json at {path_str} ({err}); displaying regions as unmapped"
            )),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_empty_and_populated_held_json() {
        let empty = parse_held_json("{}", "held.json").unwrap();
        assert!(empty.is_empty());

        let sample = r#"{
            "mch_alpha": {
                "regions": [
                    {
                        "name": "reg_alpha",
                        "at": 0,
                        "size": 536870912,
                        "own": "lay_alpha_own",
                        "under": ["lay_base_01", "lay_point_02"]
                    }
                ],
                "volumes": [],
                "served": []
            },
            "mch_beta": {
                "regions": [
                    {
                        "name": "reg_beta",
                        "own": "lay_beta_own",
                        "under": ["lay_base_01"]
                    }
                ]
            }
        }"#;
        let parsed = parse_held_json(sample, "held.json").unwrap();
        let (mch, meta) = parsed.lookup_region("reg_alpha").unwrap();
        assert_eq!(mch, "mch_alpha");
        assert_eq!(meta.own, "lay_alpha_own");
        assert_eq!(meta.under, vec!["lay_base_01", "lay_point_02"]);

        let (mch_b, meta_b) = parsed.lookup_region("reg_beta").unwrap();
        assert_eq!(mch_b, "mch_beta");
        assert_eq!(meta_b.under, vec!["lay_base_01"]);
        assert!(parsed.lookup_region("missing").is_none());
    }

    #[test]
    fn missing_file_degrades_gracefully_with_warning() {
        let path = Path::new("/nonexistent/virtax/held.json");
        let (meta, warning) = load_held_json_or_empty(path);
        assert!(meta.is_empty());
        assert!(warning.is_some());
    }
}
