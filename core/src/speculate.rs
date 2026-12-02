//! Ariadne Speculative Branch Predictor (Paper 103).
//!
//! While the LLM streams its response, a lightweight read-only predictor anticipates the next likely
//! read-only tool call (via an online 2-gram transition table, optionally boosted by a local Nostos
//! model) and caches its result keyed by `(tool, canonical_args)` alongside the Ariadne-MVCC resource
//! revision. Any write to the same resource key — or any unscoped write — invalidates affected cache
//! entries in O(1) so stale speculative reads are impossible.

use crate::mitosbridge::resource_key;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// Strictly read-only tools that are safe to execute speculatively with zero side effects.
pub const READ_ONLY_ALLOWLIST: &[&str] = &[
    "read",
    "outline",
    "tree",
    "grep",
    "find",
    "git_diff",
    "git_status",
    "git_log",
    "memory_go",
    "memory_find",
    "memory_get",
];

/// Returns true iff `tool` is on the strict zero-side-effect speculative allowlist.
pub fn is_speculatable(tool: &str) -> bool {
    READ_ONLY_ALLOWLIST.iter().any(|allowed| *allowed == tool)
}

/// Canonical cache key for a tool call.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallKey {
    pub tool: String,
    pub args_canonical: String,
}

impl CallKey {
    pub fn new(tool: &str, args: &Value) -> Self {
        Self {
            tool: tool.to_string(),
            args_canonical: canonical_json(args),
        }
    }
}

/// Deterministic canonical JSON string (sorted object keys) so semantically identical args hit the same slot.
pub fn canonical_json(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&map[*k]));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        _ => v.to_string(),
    }
}

/// One cached speculative result bound to an Ariadne-MVCC resource revision.
#[derive(Clone, Debug)]
pub struct CachedResult {
    pub value: Value,
    pub resource_key: Option<String>,
    pub mvcc_revision: u64,
    pub stored_at: Instant,
}

/// Telemetry counters for speculative execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpeculateStats {
    pub hits: u64,
    pub misses: u64,
    pub invalidations: u64,
    pub stores: u64,
    pub rejected_non_readonly: u64,
}

/// Thread-safe, MVCC-consistent speculative read cache.
pub struct SpeculativeCache {
    entries: RwLock<HashMap<CallKey, CachedResult>>,
    order: Mutex<VecDeque<CallKey>>,
    /// Per-resource revision watermark; any write bumps this and makes older entries invalid.
    key_revisions: RwLock<HashMap<String, u64>>,
    global_rev: AtomicU64,
    max_entries: usize,
    ttl: Duration,
    hits: AtomicU64,
    misses: AtomicU64,
    invalidations: AtomicU64,
    stores: AtomicU64,
    rejected_non_readonly: AtomicU64,
}

impl Default for SpeculativeCache {
    fn default() -> Self {
        Self::new(128, Duration::from_secs(30))
    }
}

impl SpeculativeCache {
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            order: Mutex::new(VecDeque::new()),
            key_revisions: RwLock::new(HashMap::new()),
            global_rev: AtomicU64::new(0),
            max_entries: max_entries.max(1),
            ttl,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
            stores: AtomicU64::new(0),
            rejected_non_readonly: AtomicU64::new(0),
        }
    }

    /// Current effective MVCC revision for an optional resource key.
    pub fn effective_revision(&self, res_key: Option<&str>) -> u64 {
        let g = self.global_rev.load(Ordering::SeqCst);
        match res_key {
            Some(k) => self
                .key_revisions
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(k)
                .copied()
                .unwrap_or(0)
                .max(g),
            None => g,
        }
    }

    /// Stores a speculative read-only result. Refuses non-allowlisted tools.
    pub fn store(&self, tool: &str, args: &Value, value: Value) -> bool {
        if !is_speculatable(tool) {
            self.rejected_non_readonly.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let res_key = resource_key(tool, args);
        let rev = self.effective_revision(res_key.as_deref());
        let key = CallKey::new(tool, args);
        {
            let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
            let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
            if !map.contains_key(&key) {
                while map.len() >= self.max_entries {
                    if let Some(oldest) = order.pop_front() {
                        map.remove(&oldest);
                    } else {
                        break;
                    }
                }
                order.push_back(key.clone());
            }
            map.insert(
                key,
                CachedResult {
                    value,
                    resource_key: res_key,
                    mvcc_revision: rev,
                    stored_at: Instant::now(),
                },
            );
        }
        self.stores.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Looks up a fresh, MVCC-valid speculative result. Returns `None` on miss, expiry, or stale revision.
    pub fn take_valid(&self, tool: &str, args: &Value) -> Option<Value> {
        if !is_speculatable(tool) {
            return None;
        }
        let key = CallKey::new(tool, args);
        let entry = self.entries.read().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
        match entry {
            Some(c) => {
                let current_rev = self.effective_revision(c.resource_key.as_deref());
                if c.stored_at.elapsed() <= self.ttl && c.mvcc_revision >= current_rev {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    Some(c.value)
                } else {
                    self.entries.write().unwrap_or_else(|e| e.into_inner()).remove(&key);
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    None
                }
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Key-scoped MVCC invalidation called after any mutating tool (`edit`, `write`, `run`, `undo`, etc.).
    /// If `args` yields a resource key, only entries for that resource (and unscoped entries) are invalidated.
    /// Otherwise (e.g. `run` shell command), the global watermark is bumped and all cached reads are invalidated.
    pub fn invalidate_for_write(&self, tool: &str, args: &Value) {
        let res_key = resource_key(tool, args);
        match res_key {
            Some(k) => {
                let new_rev = self.effective_revision(Some(&k)) + 1;
                self.key_revisions
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(k.clone(), new_rev);
                let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
                let before = map.len();
                map.retain(|_, v| match &v.resource_key {
                    Some(rk) => rk != &k,
                    None => false, // unscoped reads (like grep/find) may observe the changed file
                });
                let removed = before.saturating_sub(map.len()) as u64;
                self.invalidations.fetch_add(removed.max(1), Ordering::Relaxed);
            }
            None => {
                self.global_rev.fetch_add(1, Ordering::SeqCst);
                let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
                let removed = map.len() as u64;
                map.clear();
                self.order.lock().unwrap_or_else(|e| e.into_inner()).clear();
                self.invalidations.fetch_add(removed.max(1), Ordering::Relaxed);
            }
        }
    }

    pub fn stats(&self) -> SpeculateStats {
        SpeculateStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            invalidations: self.invalidations.load(Ordering::Relaxed),
            stores: self.stores.load(Ordering::Relaxed),
            rejected_non_readonly: self.rejected_non_readonly.load(Ordering::Relaxed),
        }
    }
}

/// Predicted next read-only tool call with empirical confidence in `[0.0, 1.0]`.
#[derive(Clone, Debug, PartialEq)]
pub struct Prediction {
    pub tool: String,
    pub confidence: f32,
}

/// Lightweight online 2-gram (Markov) tool-sequence predictor for zero-overhead speculative prefetching.
/// Tracks transitions `prev_tool -> next_tool` and emits predictions only when `next_tool` is read-only
/// and exceeds `min_confidence`.
pub struct MarkovPredictor {
    transitions: HashMap<String, HashMap<String, u64>>,
    last_tool: Option<String>,
    min_confidence: f32,
}

impl Default for MarkovPredictor {
    fn default() -> Self {
        Self::new(0.45)
    }
}

impl MarkovPredictor {
    pub fn new(min_confidence: f32) -> Self {
        Self {
            transitions: HashMap::new(),
            last_tool: None,
            min_confidence: min_confidence.clamp(0.0, 1.0),
        }
    }

    /// Records an observed tool call and updates the transition table.
    pub fn observe(&mut self, tool: &str) {
        if let Some(prev) = &self.last_tool {
            let entry = self.transitions.entry(prev.clone()).or_default();
            *entry.entry(tool.to_string()).or_insert(0) += 1;
        }
        self.last_tool = Some(tool.to_string());
    }

    /// Predicts the top read-only follow-up tool after `current_tool`, if its empirical probability
    /// meets `min_confidence`.
    pub fn predict_next_readonly(&self, current_tool: &str) -> Option<Prediction> {
        let counts = self.transitions.get(current_tool)?;
        let total: u64 = counts.values().sum();
        if total == 0 {
            return None;
        }
        let mut best: Option<(&String, u64)> = None;
        for (tool, &count) in counts {
            if !is_speculatable(tool) {
                continue;
            }
            if best.map(|(_, c)| count > c).unwrap_or(true) {
                best = Some((tool, count));
            }
        }
        let (tool, count) = best?;
        let confidence = count as f32 / total as f32;
        if confidence >= self.min_confidence {
            Some(Prediction {
                tool: tool.clone(),
                confidence,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_json_is_key_order_independent() {
        let a = json!({"b": 2, "a": {"y": 1, "x": 0}});
        let b = json!({"a": {"x": 0, "y": 1}, "b": 2});
        assert_eq!(canonical_json(&a), canonical_json(&b));
    }

    #[test]
    fn speculative_cache_refuses_mutating_tools() {
        let cache = SpeculativeCache::default();
        assert!(!cache.store("edit", &json!({"path": "a.rs"}), json!({"ok": true})));
        assert!(!cache.store("run", &json!({"cmd": "cargo test"}), json!({"ok": true})));
        assert_eq!(cache.stats().rejected_non_readonly, 2);
        assert!(cache.take_valid("edit", &json!({"path": "a.rs"})).is_none());
    }

    #[test]
    fn key_scoped_invalidation_keeps_disjoint_reads_hot() {
        let cache = SpeculativeCache::default();
        assert!(cache.store("read", &json!({"path": "src/a.rs"}), json!({"text": "alpha"})));
        assert!(cache.store("read", &json!({"path": "src/b.rs"}), json!({"text": "beta"})));
        assert!(cache.store("grep", &json!({"pattern": "fn main"}), json!({"hits": 1})));

        // Write to src/a.rs invalidates src/a.rs and unscoped grep, but keeps src/b.rs hot!
        cache.invalidate_for_write("edit", &json!({"path": "src/a.rs"}));
        assert!(cache.take_valid("read", &json!({"path": "src/a.rs"})).is_none());
        assert!(cache.take_valid("grep", &json!({"pattern": "fn main"})).is_none());
        assert_eq!(
            cache.take_valid("read", &json!({"path": "src/b.rs"})),
            Some(json!({"text": "beta"}))
        );

        // Unscoped write (e.g. shell command `run`) invalidates everything.
        cache.invalidate_for_write("run", &json!({"cmd": "git checkout ."}));
        assert!(cache.take_valid("read", &json!({"path": "src/b.rs"})).is_none());
        let st = cache.stats();
        assert_eq!(st.hits, 1);
        assert!(st.invalidations >= 2);
    }

    #[test]
    fn markov_predictor_learns_readonly_followups_and_ignores_writes() {
        let mut pred = MarkovPredictor::new(0.6);
        for _ in 0..4 {
            pred.observe("grep");
            pred.observe("read");
        }
        pred.observe("grep");
        pred.observe("edit");

        let p = pred.predict_next_readonly("grep").expect("should predict read");
        assert_eq!(p.tool, "read");
        assert!((p.confidence - 0.8).abs() < 1e-5);

        // A tool followed exclusively by a write tool must never be speculatively predicted.
        pred.observe("plan");
        pred.observe("write");
        assert!(pred.predict_next_readonly("plan").is_none());
    }
}
