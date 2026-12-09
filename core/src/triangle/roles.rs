//! Stateless local worker roles (`Utis`, `Telemach`, `Nostos`), context budgets,
//! model slot resolution, and the fail-closed `UtisShield` privacy/secret bridge.

use crate::config::Ctx;
use crate::pii;
use crate::privacy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static REDACTION_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TriangleRole {
    Utis,
    Orchestrator,
    Telemach,
    Nostos,
    #[serde(rename = "cloud_worker", alias = "cloud-worker", alias = "cloud:fast")]
    CloudWorker,
}

impl TriangleRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Utis => "utis",
            Self::Orchestrator => "orchestrator",
            Self::Telemach => "telemach",
            Self::Nostos => "nostos",
            Self::CloudWorker => "cloud_worker",
        }
    }

    pub fn context_budget_tokens(&self) -> usize {
        match self {
            Self::Utis => 1_024,
            Self::Nostos => 1_024,
            Self::Telemach => 4_096,
            Self::CloudWorker => 16_384,
            Self::Orchestrator => 200_000,
        }
    }

    pub fn is_stateless(&self) -> bool {
        !matches!(self, Self::Orchestrator)
    }

    pub fn default_slot(&self) -> &'static str {
        match self {
            Self::Utis => "local:utis",
            Self::Orchestrator => "deep",
            Self::Telemach => "local:telemach",
            Self::Nostos => "local:nostos",
            Self::CloudWorker => "cloud:fast",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "utis" | "local:utis" => Some(Self::Utis),
            "orchestrator" | "head" | "kopf" | "deep" => Some(Self::Orchestrator),
            "telemach" | "local:telemach" => Some(Self::Telemach),
            "nostos" | "local:nostos" => Some(Self::Nostos),
            "cloud_worker" | "cloud-worker" | "cloud:fast" | "cloudworker" => Some(Self::CloudWorker),
            _ => None,
        }
    }
}

/// Resolves the configured model spec for a triangle role from `config.json`.
pub fn resolve_slot(ctx: &Ctx, role: TriangleRole) -> String {
    let key = role.as_str();
    ctx.cfg["triangle"]["slots"][key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            if role == TriangleRole::Orchestrator {
                ctx.cfg["roles"]["deep"].as_str().filter(|s| !s.trim().is_empty())
            } else {
                None
            }
        })
        .unwrap_or_else(|| role.default_slot())
        .to_string()
}

/// Fail-closed privacy & secret filter guarding every `Local -> Cloud` edge.
/// Secrets are permanently scrubbed by `privacy::mask`; structured PII spans receive reversible
/// local-only placeholders restored only on `Cloud -> Local` handoffs to `Telemach`/`Nostos`.
#[derive(Debug, Default)]
pub struct UtisShield {
    tables: Mutex<HashMap<String, Vec<(String, String)>>>,
}

#[derive(Debug, Clone)]
pub struct ShieldedValue {
    pub redaction_id: String,
    pub redacted_count: usize,
    pub value: Value,
}

impl UtisShield {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sanitize_for_cloud(&self, input: &Value) -> ShieldedValue {
        let seq = REDACTION_SEQ.fetch_add(1, Ordering::Relaxed);
        let redaction_id = format!("utis-{seq}");
        let mut table: Vec<(String, String)> = Vec::new();
        let mut hits = 0usize;
        let value = self.walk_mask(input, &redaction_id, &mut table, &mut hits);
        if !table.is_empty() {
            if let Ok(mut guard) = self.tables.lock() {
                guard.insert(redaction_id.clone(), table);
            }
        }
        ShieldedValue {
            redaction_id,
            redacted_count: hits,
            value,
        }
    }

    /// Restores reversible PII placeholders ONLY for local specialist execution (`Telemach`/`Nostos`).
    pub fn restore_for_local(&self, redaction_id: &str, value: &Value) -> Value {
        let table = self
            .tables
            .lock()
            .ok()
            .and_then(|g| g.get(redaction_id).cloned())
            .unwrap_or_default();
        if table.is_empty() {
            return value.clone();
        }
        walk_restore(value, &table)
    }

    /// Frees local redaction placeholders after a Triangle turn finishes cleanly.
    pub fn evict(&self, redaction_id: &str) {
        if let Ok(mut guard) = self.tables.lock() {
            guard.remove(redaction_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn table_len(&self) -> usize {
        self.tables.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn mask_string_fail_closed(&self, text: &str, redaction_id: &str, table: &mut Vec<(String, String)>) -> (String, usize) {
        // 1. Reversible local PII spans first
        let found = pii::spans(text);
        let mut with_placeholders = String::with_capacity(text.len());
        let mut last = 0usize;
        let mut hits = 0usize;
        for s in &found {
            let orig = &text[s.start..s.end];
            let token = format!("[utis:{}:{}:{}]", redaction_id, s.kind, table.len());
            table.push((token.clone(), orig.to_string()));
            with_placeholders.push_str(&text[last..s.start]);
            with_placeholders.push_str(&token);
            last = s.end;
            hits += 1;
        }
        with_placeholders.push_str(&text[last..]);

        // 2. Irreversible secret sweep as unbypassable fail-closed floor
        let (scrubbed, sec_hits) = privacy::mask(&with_placeholders);
        hits += sec_hits;

        // 3. Second PII floor in case secret scrubbing uncovered boundary text
        let (final_text, extra_pii) = pii::mask(&scrubbed);
        hits += extra_pii;
        (final_text, hits)
    }

    fn walk_mask(
        &self,
        val: &Value,
        redaction_id: &str,
        table: &mut Vec<(String, String)>,
        hits: &mut usize,
    ) -> Value {
        match val {
            Value::String(s) => {
                let (masked, h) = self.mask_string_fail_closed(s, redaction_id, table);
                *hits += h;
                Value::String(masked)
            }
            Value::Array(arr) => {
                Value::Array(arr.iter().map(|v| self.walk_mask(v, redaction_id, table, hits)).collect())
            }
            Value::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(k.clone(), self.walk_mask(v, redaction_id, table, hits));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
}

fn walk_restore(val: &Value, table: &[(String, String)]) -> Value {
    match val {
        Value::String(s) => {
            let mut next = s.clone();
            for (tok, orig) in table {
                if next.contains(tok) {
                    next = next.replace(tok, orig);
                }
            }
            Value::String(next)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(|v| walk_restore(v, table)).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), walk_restore(v, table));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roles_have_expected_stateless_budgets_and_slots() {
        assert!(TriangleRole::Utis.is_stateless());
        assert!(TriangleRole::Nostos.is_stateless());
        assert!(TriangleRole::Telemach.is_stateless());
        assert!(TriangleRole::CloudWorker.is_stateless());
        assert!(!TriangleRole::Orchestrator.is_stateless());
        assert_eq!(TriangleRole::Utis.context_budget_tokens(), 1_024);
        assert_eq!(TriangleRole::Nostos.context_budget_tokens(), 1_024);
        assert_eq!(TriangleRole::Telemach.context_budget_tokens(), 4_096);
        assert_eq!(TriangleRole::CloudWorker.context_budget_tokens(), 16_384);
        assert_eq!(TriangleRole::Orchestrator.context_budget_tokens(), 200_000);
        assert_eq!(TriangleRole::from_name("local:telemach"), Some(TriangleRole::Telemach));
        assert_eq!(TriangleRole::from_name("cloud:fast"), Some(TriangleRole::CloudWorker));
        assert_eq!(TriangleRole::CloudWorker.default_slot(), "cloud:fast");
    }

    #[test]
    fn utis_shield_masks_secrets_permanently_and_restores_pii_locally() {
        let shield = UtisShield::new();
        let raw = json!({
            "task": "Mail an rene.sch@example.org mit api_key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789 prüfen"
        });
        let shielded = shield.sanitize_for_cloud(&raw);
        let cloud_str = shielded.value["task"].as_str().unwrap();
        assert!(!cloud_str.contains("rene.sch@example.org"), "email must never reach cloud: {cloud_str}");
        assert!(!cloud_str.contains("abcdefghijklmnopqrstuvwxyz0123456789"), "secret must never reach cloud: {cloud_str}");
        assert!(shielded.redacted_count >= 2);

        // Local worker can recover PII email from local table, while API secret remains permanently masked
        let local_restored = shield.restore_for_local(&shielded.redaction_id, &shielded.value);
        let local_str = local_restored["task"].as_str().unwrap();
        assert!(local_str.contains("rene.sch@example.org"), "local restoration missing email: {local_str}");
        assert!(!local_str.contains("abcdefghijklmnopqrstuvwxyz0123456789"), "secret must remain scrubbed locally too");
    }
}
