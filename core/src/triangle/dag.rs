//! Topological DAG planner, frozen module contracts (`contract_hash`), 1-hop dependency
//! subgraph injection ($\mathcal{O}(1)$ context), and exclusive file-ownership locks for LTP v2.

use crate::brief::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagNode {
    pub id: String,
    pub path: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_lang")]
    pub language: String,
}

fn default_lang() -> String {
    "python".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectDag {
    pub nodes: Vec<DagNode>,
}

impl ProjectDag {
    /// Returns nodes in deterministic topological order (dependencies strictly before dependents).
    pub fn topological_order(&self) -> Result<Vec<&DagNode>, String> {
        let mut by_id: HashMap<&str, &DagNode> = HashMap::new();
        for node in &self.nodes {
            let id = node.id.trim();
            if id.is_empty() {
                return Err("DAG node id cannot be empty".into());
            }
            if by_id.insert(id, node).is_some() {
                return Err(format!("duplicate DAG node id `{id}`"));
            }
        }

        let mut indegree: HashMap<&str, usize> = HashMap::new();
        let mut reverse: HashMap<&str, Vec<&str>> = HashMap::new();
        for node in &self.nodes {
            let id = node.id.trim();
            indegree.entry(id).or_insert(0);
            let mut seen_deps = HashSet::new();
            for dep in &node.depends_on {
                let d = dep.trim();
                if d == id {
                    return Err(format!("DAG node `{id}` cannot depend on itself"));
                }
                if !by_id.contains_key(d) {
                    return Err(format!("DAG node `{id}` depends on missing node `{d}`"));
                }
                if seen_deps.insert(d) {
                    *indegree.entry(id).or_insert(0) += 1;
                    reverse.entry(d).or_default().push(id);
                }
            }
        }

        let mut ready: BTreeSet<&str> = indegree
            .iter()
            .filter_map(|(id, &deg)| if deg == 0 { Some(*id) } else { None })
            .collect();
        let mut ordered = Vec::with_capacity(self.nodes.len());

        while let Some(next_id) = ready.pop_first() {
            ordered.push(by_id[next_id]);
            if let Some(dependents) = reverse.get(next_id) {
                for dep_id in dependents {
                    let deg = indegree.get_mut(dep_id).ok_or("internal DAG state error")?;
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(dep_id);
                    }
                }
            }
        }

        if ordered.len() != self.nodes.len() {
            return Err("DAG contains a dependency cycle".into());
        }
        Ok(ordered)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleContract {
    pub node_id: String,
    pub path: String,
    pub exports: Vec<String>,
    pub imports: Vec<String>,
    pub contract_hash: String,
}

#[derive(Debug, Clone, Default)]
pub struct ContractRegistry {
    by_key: HashMap<String, ModuleContract>,
}

fn validate_safe_relative(rel_path: &str) -> Result<PathBuf, String> {
    let clean = rel_path.trim();
    if clean.is_empty() {
        return Err("module path cannot be empty".into());
    }
    let pb = PathBuf::from(clean);
    if !pb
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(format!("unsafe relative module path: `{clean}`"));
    }
    Ok(pb)
}

pub fn extract_public_exports(source: &str, ext: &str) -> Vec<String> {
    let mut exports = Vec::new();
    let mut current_class: Option<String> = None;
    for line in source.lines() {
        let trimmed_end = line.trim_end();
        let indent = line.len().saturating_sub(line.trim_start().len());
        let t = line.trim_start();
        if ext == "py" {
            if indent == 0 {
                if let Some(cls) = t.strip_prefix("class ") {
                    let sig = cls.trim_end_matches(':').trim().to_string();
                    let cname = sig.split(['(', ':']).next().unwrap_or(&sig).trim().to_string();
                    current_class = Some(cname);
                    exports.push(format!("class {sig}"));
                    continue;
                }
                current_class = None;
                if t.starts_with("def ") || t.starts_with("async def ") {
                    exports.push(trimmed_end.trim().trim_end_matches(':').to_string());
                }
            } else if indent <= 4 {
                if let Some(rest) = t.strip_prefix("async def ").or_else(|| t.strip_prefix("def ")) {
                    let sig = rest.trim_end_matches(':').trim();
                    let prefix = current_class
                        .as_deref()
                        .map(|c| format!("{c}."))
                        .unwrap_or_default();
                    exports.push(format!("{prefix}{sig}"));
                } else if current_class.is_some()
                    && !t.starts_with('#')
                    && !t.starts_with('@')
                    && !t.starts_with("return ")
                    && t.contains(':')
                    && t.split(':').next().map(|lhs| lhs.trim().chars().all(|c| c.is_alphanumeric() || c == '_')).unwrap_or(false)
                {
                    let prefix = current_class.as_deref().unwrap_or("");
                    exports.push(format!("{prefix}.{t}"));
                }
            } else if indent == 8 && current_class.is_some() && t.starts_with("self.") && t.contains('=') && !t.contains("==") {
                let prefix = current_class.as_deref().unwrap_or("");
                let attr_decl = format!("{prefix}.{}", t);
                if !exports.contains(&attr_decl) {
                    exports.push(attr_decl);
                }
            }
        } else if matches!(
            ext,
            "rs" | "ts" | "tsx" | "js" | "jsx"
        ) {
            if indent <= 4
                && (t.starts_with("pub ")
                    || t.starts_with("fn ")
                    || t.starts_with("struct ")
                    || t.starts_with("enum ")
                    || t.starts_with("export "))
            {
                let sig = t.split('{').next().unwrap_or(t).trim().to_string();
                if !sig.is_empty() {
                    exports.push(sig);
                }
            }
        }
    }
    exports
}

pub fn extract_imports(source: &str, ext: &str) -> Vec<String> {
    let mut imports = Vec::new();
    for line in source.lines() {
        let t = line.trim();
        let keep = match ext {
            "py" => t.starts_with("import ") || t.starts_with("from "),
            "rs" => t.starts_with("use ") || t.starts_with("pub use ") || t.starts_with("mod "),
            _ => t.starts_with("import ") || t.starts_with("export ") && t.contains(" from "),
        };
        if keep && !imports.contains(&t.to_string()) {
            imports.push(t.to_string());
        }
    }
    imports
}

impl ContractRegistry {
    /// Parses a completed module from `work_root/rel_path`, freezes its public contract, and
    /// computes the canonical SHA-256 `contract_hash`.
    pub fn freeze_module(
        &mut self,
        work_root: &Path,
        node_id: &str,
        rel_path: &str,
    ) -> Result<ModuleContract, String> {
        let rel = validate_safe_relative(rel_path)?;
        let abs = work_root.join(&rel);
        let src = std::fs::read_to_string(&abs)
            .map_err(|e| format!("freeze_module read {}: {e}", abs.display()))?;
        let ext = abs
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("py")
            .to_ascii_lowercase();
        let exports = extract_public_exports(&src, &ext);
        let imports = extract_imports(&src, &ext);
        let canonical = json!({
            "node_id": node_id,
            "path": rel_path,
            "exports": exports,
            "imports": imports,
        });
        let contract_hash = sha256_hex(&serde_json::to_vec(&canonical).unwrap_or_default());
        let contract = ModuleContract {
            node_id: node_id.to_string(),
            path: rel_path.to_string(),
            exports,
            imports,
            contract_hash,
        };
        self.by_key.insert(node_id.to_string(), contract.clone());
        self.by_key.insert(rel_path.to_string(), contract.clone());
        Ok(contract)
    }

    pub fn get(&self, id_or_path: &str) -> Option<&ModuleContract> {
        self.by_key.get(id_or_path)
    }

    /// Builds ONLY the 1-hop dependency subgraph context for `node`, capped at `max_tokens`.
    pub fn build_1hop_subgraph(&self, node: &DagNode, max_tokens: usize) -> String {
        if node.depends_on.is_empty() {
            return String::new();
        }
        let max_chars = max_tokens.max(128).saturating_mul(4);
        let mut out = String::new();
        for dep in &node.depends_on {
            if let Some(c) = self.by_key.get(dep.as_str()) {
                let short_hash = &c.contract_hash[..12.min(c.contract_hash.len())];
                out.push_str(&format!("# dep {} ({}) [contract:{}]\n", c.path, c.node_id, short_hash));
                for exp in c.exports.iter().take(20) {
                    out.push_str("  ");
                    out.push_str(exp);
                    out.push('\n');
                }
            }
            if out.len() >= max_chars {
                out.truncate(max_chars);
                break;
            }
        }
        out.trim_end().to_string()
    }
}

/// Exclusive per-file ownership lock table ensuring concurrent cluster workers never edit the same
/// file simultaneously.
#[derive(Debug, Default)]
pub struct OwnershipLockTable {
    locked_paths: Mutex<HashSet<String>>,
}

#[derive(Debug)]
pub struct FileOwnershipGuard<'a> {
    table: &'a OwnershipLockTable,
    key: String,
}

impl OwnershipLockTable {
    pub fn acquire(&self, rel_path: &str) -> Result<FileOwnershipGuard<'_>, String> {
        let key = rel_path.trim().replace('\\', "/");
        if key.is_empty() {
            return Err("cannot acquire file ownership lock for empty path".into());
        }
        let mut guard = self
            .locked_paths
            .lock()
            .map_err(|_| "ownership lock poisoned".to_string())?;
        if !guard.insert(key.clone()) {
            return Err(format!("file `{key}` is already locked by another worker"));
        }
        Ok(FileOwnershipGuard { table: self, key })
    }
}

impl Drop for FileOwnershipGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.table.locked_paths.lock() {
            guard.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topological_order_1hop_contract_lock_and_exclusive_file_ownership() {
        let dag = ProjectDag {
            nodes: vec![
                DagNode {
                    id: "service".into(),
                    path: "service.py".into(),
                    depends_on: vec!["storage".into()],
                    summary: "business logic".into(),
                    language: "python".into(),
                },
                DagNode {
                    id: "models".into(),
                    path: "models.py".into(),
                    depends_on: vec![],
                    summary: "dataclasses".into(),
                    language: "python".into(),
                },
                DagNode {
                    id: "storage".into(),
                    path: "storage.py".into(),
                    depends_on: vec!["models".into()],
                    summary: "persistence".into(),
                    language: "python".into(),
                },
            ],
        };
        let order: Vec<&str> = dag
            .topological_order()
            .unwrap()
            .into_iter()
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(order, vec!["models", "storage", "service"]);

        let cyclic = ProjectDag {
            nodes: vec![
                DagNode { id: "a".into(), path: "a.py".into(), depends_on: vec!["b".into()], summary: "".into(), language: "python".into() },
                DagNode { id: "b".into(), path: "b.py".into(), depends_on: vec!["a".into()], summary: "".into(), language: "python".into() },
            ],
        };
        assert!(cyclic.topological_order().unwrap_err().contains("cycle"));

        let dir = std::env::temp_dir().join(format!(
            "penelope-ltp-dag-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("models.py"),
            "from dataclasses import dataclass\n\n@dataclass\nclass Item:\n    name: str\n    def label(self) -> str:\n        return self.name\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("storage.py"),
            "from models import Item\n\nclass Repo:\n    def save(self, item: Item) -> None:\n        pass\n",
        )
        .unwrap();

        let mut reg = ContractRegistry::default();
        let c_models = reg.freeze_module(&dir, "models", "models.py").unwrap();
        assert_eq!(c_models.contract_hash.len(), 64);
        assert!(c_models.exports.iter().any(|e| e.contains("class Item")));

        let c_storage = reg.freeze_module(&dir, "storage", "storage.py").unwrap();
        assert_ne!(c_models.contract_hash, c_storage.contract_hash);

        // Service depends ONLY on storage (1-hop), so models.py is NOT injected into service's 1-hop context!
        let one_hop = reg.build_1hop_subgraph(&dag.nodes[0], 1200);
        assert!(one_hop.contains("storage.py"), "{one_hop}");
        assert!(one_hop.contains("Repo.save"), "{one_hop}");
        assert!(!one_hop.contains("models.py"), "2-hop ancestor must not leak into 1-hop subgraph: {one_hop}");

        // Exclusive file ownership lock rejects concurrent double-acquire and releases on drop
        let locks = OwnershipLockTable::default();
        let g1 = locks.acquire("storage.py").unwrap();
        assert!(locks.acquire("storage.py").unwrap_err().contains("already locked"));
        drop(g1);
        assert!(locks.acquire("storage.py").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
