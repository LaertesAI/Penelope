//! Topological DAG planner, frozen module contracts (`contract_hash`), 1-hop dependency
//! subgraph injection ($\mathcal{O}(1)$ context), and exclusive file-ownership locks for LTP v2.

use crate::brief::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

    /// Groups DAG nodes into deterministic topological waves so all nodes in a wave have their
    /// `depends_on` satisfied by strictly earlier waves and can execute concurrently.
    pub fn waves(&self) -> Result<Vec<Vec<&DagNode>>, String> {
        let ordered = self.topological_order()?;
        let mut depth_by_id: HashMap<&str, usize> = HashMap::with_capacity(ordered.len());
        let mut max_depth = 0usize;
        for node in &ordered {
            let mut d = 0usize;
            for dep in &node.depends_on {
                if let Some(&dep_d) = depth_by_id.get(dep.trim()) {
                    d = d.max(dep_d + 1);
                }
            }
            depth_by_id.insert(node.id.trim(), d);
            max_depth = max_depth.max(d);
        }
        let mut grouped: Vec<Vec<&DagNode>> = vec![Vec::new(); max_depth + usize::from(!ordered.is_empty())];
        for node in ordered {
            let d = depth_by_id[node.id.trim()];
            grouped[d].push(node);
        }
        for wave in &mut grouped {
            wave.sort_by(|a, b| a.id.cmp(&b.id));
        }
        grouped.retain(|w| !w.is_empty());
        Ok(grouped)
    }

    /// Computes downward critical-path rank $b(v) = \hat{w}_v + \max_{u \in \text{succ}(v)} b(u)$
    /// with unit node weights ($\hat{w}_v = 1$).
    pub fn critical_path_ranks(&self) -> Result<HashMap<String, u64>, String> {
        self.critical_path_ranks_with(|_| 1)
    }

    /// Computes downward critical-path rank $b(v) = \hat{w}_v + \max_{u \in \text{succ}(v)} b(u)$
    /// using caller-provided node weight estimator $\hat{w}_v$ (clamped to $\ge 1$).
    pub fn critical_path_ranks_with<F>(&self, weight_fn: F) -> Result<HashMap<String, u64>, String>
    where
        F: Fn(&DagNode) -> u64,
    {
        let ordered = self.topological_order()?;
        let mut succ: HashMap<&str, Vec<&str>> = HashMap::with_capacity(ordered.len());
        for node in &ordered {
            let id = node.id.trim();
            for dep in &node.depends_on {
                succ.entry(dep.trim()).or_default().push(id);
            }
        }
        let mut ranks: HashMap<String, u64> = HashMap::with_capacity(ordered.len());
        for &node in ordered.iter().rev() {
            let w = weight_fn(node).max(1);
            let max_succ = succ
                .get(node.id.trim())
                .map(|children| {
                    children
                        .iter()
                        .filter_map(|c| ranks.get(*c))
                        .copied()
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            ranks.insert(node.id.trim().to_string(), w.saturating_add(max_succ));
        }
        Ok(ranks)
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    let lang = crate::repomap::StructuralLang::from_ext(ext);
    if lang != crate::repomap::StructuralLang::Other {
        let parsed = crate::repomap::parse_source(source, ext);
        let mut exports = Vec::new();
        for sym in parsed.symbols {
            if let Some(attr) = sym.class_attr {
                if !exports.contains(&attr) {
                    exports.push(attr);
                }
                continue;
            }
            if lang == crate::repomap::StructuralLang::Python {
                if sym.kind == "class" {
                    exports.push(sym.text);
                } else if sym.kind == "method" {
                    let sig = sym
                        .text
                        .strip_prefix("async def ")
                        .or_else(|| sym.text.strip_prefix("def "))
                        .unwrap_or(&sym.text)
                        .trim();
                    let prefix = sym
                        .scope
                        .as_deref()
                        .map(|c| format!("{c}."))
                        .unwrap_or_default();
                    exports.push(format!("{prefix}{sig}"));
                } else if sym.kind == "fn" {
                    exports.push(sym.text);
                }
            } else if sym.is_public
                || matches!(sym.kind, "fn" | "struct" | "enum" | "trait" | "impl" | "class" | "interface" | "type")
            {
                if let Some(scope) = &sym.scope {
                    if sym.kind == "method" {
                        let qualified = format!("{scope}::{}", sym.text);
                        if !exports.contains(&qualified) {
                            exports.push(qualified);
                        }
                        continue;
                    }
                }
                if !exports.contains(&sym.text) {
                    exports.push(sym.text);
                }
            }
        }
        return exports;
    }

    let mut exports = Vec::new();
    for line in source.lines() {
        let indent = line.len().saturating_sub(line.trim_start().len());
        let t = line.trim_start();
        if matches!(ext, "java" | "go" | "kt" | "kts")
            && indent <= 4
            && (t.starts_with("public ")
                || t.starts_with("interface ")
                || t.starts_with("record ")
                || t.starts_with("class ")
                || t.starts_with("func ")
                || t.starts_with("fun "))
        {
            let sig = t.split('{').next().unwrap_or(t).trim().to_string();
            if !sig.is_empty() {
                exports.push(sig);
            }
        }
    }
    exports
}

pub fn extract_imports(source: &str, ext: &str) -> Vec<String> {
    let lang = crate::repomap::StructuralLang::from_ext(ext);
    if lang != crate::repomap::StructuralLang::Other {
        return crate::repomap::parse_source(source, ext).imports;
    }
    let mut imports = Vec::new();
    for line in source.lines() {
        let t = line.trim();
        let keep = match ext {
            "java" | "kt" | "kts" => t.starts_with("package ") || t.starts_with("import "),
            "go" => t.starts_with("package ") || t.starts_with("import ") || (t.starts_with('"') && t.ends_with('"')),
            _ => t.starts_with("import ") || (t.starts_with("export ") && t.contains(" from ")),
        };
        if keep && !imports.contains(&t.to_string()) {
            imports.push(t.to_string());
        }
    }
    imports
}

pub fn extract_call_edges(source: &str, ext: &str) -> Vec<String> {
    crate::repomap::parse_source(source, ext).calls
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

    /// Deterministically combines the frozen contract hashes of all resolved `depends_on`
    /// upstream modules so multi-dependency nodes bind every 1-hop contract rather than only `.last()`.
    pub fn compose_upstream_hash(&self, depends_on: &[String]) -> Option<String> {
        let mut unique: BTreeMap<String, String> = BTreeMap::new();
        for dep in depends_on {
            if let Some(c) = self.by_key.get(dep.trim()) {
                unique.insert(c.node_id.clone(), c.contract_hash.clone());
            }
        }
        if unique.is_empty() {
            return None;
        }
        if unique.len() == 1 {
            return unique.into_values().next();
        }
        let mut joined = String::new();
        for (id, hash) in unique {
            joined.push_str(&id);
            joined.push(':');
            joined.push_str(&hash);
            joined.push('\n');
        }
        Some(sha256_hex(joined.as_bytes()))
    }

    /// Persists frozen contracts atomically to `.penelope/triangle/contracts.lock.json`.
    pub fn save_lockfile(&self, path: &Path) -> Result<(), String> {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symlink lockfile {}", path.display()));
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create lockfile dir {}: {e}", parent.display()))?;
        }
        let mut by_node: BTreeMap<String, &ModuleContract> = BTreeMap::new();
        for c in self.by_key.values() {
            by_node.entry(c.node_id.clone()).or_insert(c);
        }
        let bytes = serde_json::to_vec_pretty(&by_node)
            .map_err(|e| format!("serialize contracts.lock.json: {e}"))?;
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, &bytes)
            .map_err(|e| format!("write temp lockfile {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("rename lockfile {}: {e}", path.display()))?;
        Ok(())
    }

    /// Loads previously persisted `contracts.lock.json`.
    pub fn load_lockfile(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read lockfile {}: {e}", path.display()))?;
        let by_node: BTreeMap<String, ModuleContract> = serde_json::from_str(&raw)
            .map_err(|e| format!("parse lockfile {}: {e}", path.display()))?;
        let mut reg = Self::default();
        for (_, c) in by_node {
            reg.by_key.insert(c.node_id.clone(), c.clone());
            reg.by_key.insert(c.path.clone(), c);
        }
        Ok(reg)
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
            if out.chars().count() >= max_chars {
                out = out.chars().take(max_chars).collect();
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

    #[test]
    fn unicode_1hop_truncation_composite_hash_and_lockfile_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "penelope-ltp-dag-lock-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Multi-byte UTF-8 comment inside export header longer than 512 chars must never panic on truncation
        let long_sig = "äöüß€".repeat(160);
        std::fs::write(
            dir.join("a.py"),
            format!("def alpha_{long_sig}(x: int) -> int:\n    return x\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("b.py"),
            "def beta(y: int) -> int:\n    return y + 1\n",
        )
        .unwrap();

        let mut reg = ContractRegistry::default();
        let ca = reg.freeze_module(&dir, "mod_a", "a.py").unwrap();
        let cb = reg.freeze_module(&dir, "mod_b", "b.py").unwrap();

        let node = DagNode {
            id: "consumer".into(),
            path: "c.py".into(),
            depends_on: vec!["mod_a".into(), "mod_b".into()],
            summary: "c".into(),
            language: "python".into(),
        };
        let sub = reg.build_1hop_subgraph(&node, 128);
        assert!(sub.contains("mod_a"), "{sub}");
        assert!(sub.chars().count() <= 512);

        let composed_ab = reg.compose_upstream_hash(&["mod_a".into(), "mod_b".into()]).unwrap();
        let composed_ba = reg.compose_upstream_hash(&["mod_b".into(), "mod_a".into()]).unwrap();
        assert_eq!(composed_ab, composed_ba);
        assert_ne!(composed_ab, ca.contract_hash);
        assert_ne!(composed_ab, cb.contract_hash);
        assert_eq!(
            reg.compose_upstream_hash(&["mod_a".into()]).as_deref(),
            Some(ca.contract_hash.as_str())
        );

        let lock_path = dir.join("contracts.lock.json");
        reg.save_lockfile(&lock_path).unwrap();
        let loaded = ContractRegistry::load_lockfile(&lock_path).unwrap();
        assert_eq!(loaded.get("mod_a").unwrap().contract_hash, ca.contract_hash);
        assert_eq!(loaded.get("b.py").unwrap().contract_hash, cb.contract_hash);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn structural_extractors_and_dag_waves_handle_nested_scopes_comments_and_strings() {
        // 1. DAG waves group independent modules together before downstream dependents.
        let mut dag = ProjectDag::default();
        dag.nodes.push(DagNode {
            id: "a".into(),
            path: "a.rs".into(),
            depends_on: vec![],
            summary: "a".into(),
            language: "rust".into(),
        });
        dag.nodes.push(DagNode {
            id: "b".into(),
            path: "b.rs".into(),
            depends_on: vec![],
            summary: "b".into(),
            language: "rust".into(),
        });
        dag.nodes.push(DagNode {
            id: "c".into(),
            path: "c.rs".into(),
            depends_on: vec!["a".into(), "b".into()],
            summary: "c".into(),
            language: "rust".into(),
        });
        let waves = dag.waves().unwrap();
        assert_eq!(waves.len(), 2);
        let w0: Vec<&str> = waves[0].iter().map(|n| n.id.as_str()).collect();
        assert_eq!(w0, vec!["a", "b"]);
        assert_eq!(waves[1].iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), vec!["c"]);

        // 2. Rust exports/imports/call edges skip comments & raw strings
        let rs = r###"
// pub fn fake_comment() {}
/* use fake::block; */
use crate::db::{open_pool, Pool};
pub struct Repo {}
impl Repo {
    pub fn fetch(&self) -> Pool {
        let _s = r#"pub fn fake_raw() {} fake_call()"#;
        open_pool()
    }
}
"###;
        let rs_exp = extract_public_exports(rs, "rs");
        assert!(rs_exp.iter().any(|e| e.contains("pub struct Repo")), "{rs_exp:?}");
        assert!(rs_exp.iter().any(|e| e.contains("fetch")), "{rs_exp:?}");
        assert!(!rs_exp.iter().any(|e| e.contains("fake")), "{rs_exp:?}");
        let rs_imp = extract_imports(rs, "rs");
        assert!(rs_imp.iter().any(|i| i.contains("open_pool")), "{rs_imp:?}");
        let rs_calls = extract_call_edges(rs, "rs");
        assert!(rs_calls.contains(&"open_pool".to_string()), "{rs_calls:?}");
        assert!(!rs_calls.contains(&"fake_call".to_string()), "{rs_calls:?}");

        // 3. Python exports/imports/call edges skip triple-quoted docstrings & # comments
        let py = "\n\"\"\"\ndef fake_doc():\n    bad_call()\n\"\"\"\nimport os\nclass Svc:\n    def run(self):\n        return compute()\n";
        let py_exp = extract_public_exports(py, "py");
        assert!(py_exp.iter().any(|e| e.contains("class Svc")), "{py_exp:?}");
        assert!(py_exp.iter().any(|e| e.contains("Svc.run") || e.contains("def run")), "{py_exp:?}");
        assert!(!py_exp.iter().any(|e| e.contains("fake_doc")), "{py_exp:?}");
        let py_calls = extract_call_edges(py, "py");
        assert!(py_calls.contains(&"compute".to_string()) && !py_calls.contains(&"bad_call".to_string()), "{py_calls:?}");

        // 4. TS template literals only expose ${expr} calls, ignoring literal text
        let ts = "import { load } from './cfg';\nexport class App {\n  start() {\n    const t = `function fakeTpl() {} ${initApp()}`;\n    return load(t);\n  }\n}\n";
        let ts_exp = extract_public_exports(ts, "ts");
        assert!(ts_exp.iter().any(|e| e.contains("class App")), "{ts_exp:?}");
        assert!(!ts_exp.iter().any(|e| e.contains("fakeTpl")), "{ts_exp:?}");
        let ts_calls = extract_call_edges(ts, "ts");
        assert!(ts_calls.contains(&"initApp".to_string()) && ts_calls.contains(&"load".to_string()), "{ts_calls:?}");
    }

    #[test]
    fn critical_path_ranks_and_lockfile_deterministic_order() {
        let dag = ProjectDag {
            nodes: vec![
                DagNode { id: "leaf".into(), path: "leaf.py".into(), depends_on: vec![], summary: "leaf".into(), language: "python".into() },
                DagNode { id: "a_root".into(), path: "a.py".into(), depends_on: vec![], summary: "a".into(), language: "python".into() },
                DagNode { id: "b_mid".into(), path: "b.py".into(), depends_on: vec!["a_root".into()], summary: "b".into(), language: "python".into() },
                DagNode { id: "c_sink".into(), path: "c.py".into(), depends_on: vec!["b_mid".into()], summary: "c".into(), language: "python".into() },
            ],
        };
        let ranks = dag.critical_path_ranks().unwrap();
        assert_eq!(ranks["c_sink"], 1);
        assert_eq!(ranks["b_mid"], 2);
        assert_eq!(ranks["a_root"], 3);
        assert_eq!(ranks["leaf"], 1);
        assert!(ranks["a_root"] > ranks["leaf"]);

        // Weighted ranks: b(v) = w_v + max_{u in succ(v)} b(u)
        let weighted = dag.critical_path_ranks_with(|n| match n.id.as_str() {
            "leaf" => 10,
            "c_sink" => 4,
            "b_mid" => 3,
            "a_root" => 2,
            _ => 1,
        }).unwrap();
        assert_eq!(weighted["c_sink"], 4);
        assert_eq!(weighted["b_mid"], 7);
        assert_eq!(weighted["a_root"], 9);
        assert_eq!(weighted["leaf"], 10);

        // Lockfile entries are deterministically sorted by node.id regardless of insertion order
        let dir = std::env::temp_dir().join(format!("penelope-dag-lock-sort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("z.py"), "def z():\n    return 1\n").unwrap();
        std::fs::write(dir.join("a.py"), "def a():\n    return 2\n").unwrap();
        let mut reg = ContractRegistry::default();
        reg.freeze_module(&dir, "z_node", "z.py").unwrap();
        reg.freeze_module(&dir, "a_node", "a.py").unwrap();
        let lock_path = dir.join("contracts.lock.json");
        reg.save_lockfile(&lock_path).unwrap();
        let raw = std::fs::read_to_string(&lock_path).unwrap();
        let pos_a = raw.find("\"a_node\"").unwrap();
        let pos_z = raw.find("\"z_node\"").unwrap();
        assert!(pos_a < pos_z, "lockfile must sort entries deterministically by node.id: {raw}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
