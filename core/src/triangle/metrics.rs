//! Telemetry and deterministic throughput benchmarks for the Laertes Triangle (`LTP v1`).

use crate::triangle::protocol::{decode_bytes, encode_bytes, KnowledgePacket, MsgKind};
use crate::triangle::store::ArtifactStore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::sync::mpsc;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriangleMetrics {
    pub task_id: String,
    pub succeeded: bool,
    pub escalated: bool,
    pub cloud_tokens_used: u64,
    pub local_tokens_used: u64,
    pub monolith_baseline_tokens: u64,
    pub saved_tokens: u64,
    pub saved_pct: f64,
    pub hops: u16,
    pub local_retries: u8,
    pub p50_frame_us: f64,
    pub p99_frame_us: f64,
    pub packet_loss_count: u64,
    pub sisyphus_interventions: usize,
    pub cascade_escalations: usize,
    pub speculate_hits: u64,
    pub budget_regime: String,
    #[serde(default)]
    pub orchestrator_tokens: u64,
    #[serde(default)]
    pub telemach_tokens: u64,
    #[serde(default)]
    pub nostos_tokens: u64,
    #[serde(default)]
    pub cloud_worker_tokens: u64,
    /// The part of `cloud_tokens_used` that was input and the part that was output. A v1 run counts the total only and
    /// reports it all as input.
    #[serde(default)]
    pub cloud_in_tokens: u64,
    #[serde(default)]
    pub cloud_out_tokens: u64,
    /// Where `monolith_baseline_tokens` (and so `saved_pct`) comes from: "plan" when the plan carries a baseline, "fixed"
    /// for the constant of the pipeline. Only "plan" is a figure for this task; "fixed" is not a measurement.
    #[serde(default = "default_baseline_source")]
    pub baseline_source: String,
    #[serde(default = "default_protocol")]
    pub protocol: String,
    #[serde(default = "default_escalation_scope")]
    pub escalation_scope: String,
    #[serde(default)]
    pub local_slots_passed: usize,
    #[serde(default)]
    pub micro_repaired_slots: usize,
    #[serde(default)]
    pub escalated_slots: usize,
    #[serde(default)]
    pub continuations_used: usize,
    #[serde(default)]
    pub syntax_rollbacks: usize,
    #[serde(default)]
    pub git_checkpoints: usize,
    #[serde(default)]
    pub dag_nodes_completed: usize,
    #[serde(default)]
    pub dag_nodes_total: usize,
    #[serde(default)]
    pub module_gates_passed: usize,
    #[serde(default)]
    pub module_gates_total: usize,
}

fn default_baseline_source() -> String {
    "fixed".to_string()
}

fn default_protocol() -> String {
    "LTP v2".to_string()
}

fn default_escalation_scope() -> String {
    "single-slot".to_string()
}

impl TriangleMetrics {
    pub fn percentile_us(samples_us: &mut [f64], p: f64) -> f64 {
        if samples_us.is_empty() {
            return 0.0;
        }
        samples_us.sort_by(|a, b| a.total_cmp(b));
        let idx = ((samples_us.len() as f64 - 1.0) * p).round() as usize;
        samples_us[idx.min(samples_us.len() - 1)]
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub frames: usize,
    pub raw_elapsed_ms: f64,
    pub raw_frames_per_sec: f64,
    pub mpsc_elapsed_ms: f64,
    pub mpsc_frames_per_sec: f64,
    pub journaled_frames: usize,
    pub journaled_elapsed_ms: f64,
    pub journaled_frames_per_sec: f64,
    pub p50_frame_us: f64,
    pub p99_frame_us: f64,
    pub packet_loss_count: u64,
}

/// Benchmarks raw in-memory encode+SHA256+decode, bounded multi-thread `mpsc` LTP v1 transport,
/// and crash-safe disk journaling separately for honest throughput reporting.
pub fn run_benchmark(store_dir: &Path, frames: usize, journal_sample: usize) -> Result<BenchmarkReport, String> {
    let n = frames.max(100);
    let payload = br#"{"task":"bench","from":"orchestrator","to":"telemach","op":"apply_patch","files":["src/lib.rs"]}"#;

    // 1. Raw in-memory codec throughput (encode + SHA-256 + decode)
    let mut latencies_us = Vec::with_capacity(n.min(4096));
    let raw_start = Instant::now();
    for i in 0..n {
        let t0 = Instant::now();
        let wire = encode_bytes(MsgKind::DiffProposal, payload, false)?;
        let dec = decode_bytes(&wire)?;
        if dec.payload.len() != payload.len() {
            return Err("raw benchmark decode length mismatch".into());
        }
        if i < 4096 {
            latencies_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
        }
    }
    let raw_secs = raw_start.elapsed().as_secs_f64().max(1e-9);

    // 2. Bounded multi-thread mpsc pipeline transfer (producer -> consumer over sync_channel(64))
    let mpsc_start = Instant::now();
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
    let consumer = std::thread::spawn(move || -> Result<usize, String> {
        let mut count = 0usize;
        while let Ok(frame) = rx.recv() {
            let dec = decode_bytes(&frame)?;
            if dec.payload.len() != payload.len() {
                return Err("mpsc length mismatch".into());
            }
            count += 1;
        }
        Ok(count)
    });
    for _ in 0..n {
        let frame = encode_bytes(MsgKind::ToolBatch, payload, false)?;
        tx.send(frame).map_err(|e| format!("mpsc send: {e}"))?;
    }
    drop(tx);
    let received = consumer
        .join()
        .map_err(|_| "mpsc consumer thread panicked".to_string())??;
    let mpsc_secs = mpsc_start.elapsed().as_secs_f64().max(1e-9);
    let loss_mpsc = n.saturating_sub(received) as u64;

    // 3. Crash-safe disk journal sample (includes SHA-256 packet + fsync)
    let j_n = journal_sample.clamp(5, 200);
    let store = ArtifactStore::open(store_dir)?;
    let journal = store.journal();
    let j_start = Instant::now();
    let mut prev_hash = None;
    for i in 0..j_n {
        let pkt = KnowledgePacket::new(
            "bench-journal",
            (i as u16).min(6),
            6,
            "orchestrator",
            "telemach",
            prev_hash,
            json!({"seq": i}),
        );
        prev_hash = Some(pkt.content_hash.clone());
        journal.append(MsgKind::TaskDispatch, &pkt, false)?;
    }
    let j_secs = j_start.elapsed().as_secs_f64().max(1e-9);
    let recovered = journal.replay_and_recover()?;
    let loss_journal = j_n.saturating_sub(recovered.len()) as u64;

    Ok(BenchmarkReport {
        frames: n,
        raw_elapsed_ms: (raw_secs * 1000.0 * 100.0).round() / 100.0,
        raw_frames_per_sec: (n as f64 / raw_secs).round(),
        mpsc_elapsed_ms: (mpsc_secs * 1000.0 * 100.0).round() / 100.0,
        mpsc_frames_per_sec: (n as f64 / mpsc_secs).round(),
        journaled_frames: j_n,
        journaled_elapsed_ms: (j_secs * 1000.0 * 100.0).round() / 100.0,
        journaled_frames_per_sec: (j_n as f64 / j_secs).round(),
        p50_frame_us: (TriangleMetrics::percentile_us(&mut latencies_us, 0.50) * 100.0).round() / 100.0,
        p99_frame_us: (TriangleMetrics::percentile_us(&mut latencies_us, 0.99) * 100.0).round() / 100.0,
        packet_loss_count: loss_mpsc + loss_journal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_handles_empty_single_and_sorted_percentiles() {
        let mut empty = Vec::<f64>::new();
        assert_eq!(TriangleMetrics::percentile_us(&mut empty, 0.99), 0.0);
        let mut samples = vec![50.0, 10.0, 30.0, 20.0, 40.0];
        assert_eq!(TriangleMetrics::percentile_us(&mut samples, 0.50), 30.0);
        assert_eq!(TriangleMetrics::percentile_us(&mut samples, 0.99), 50.0);
    }

    #[test]
    fn benchmark_runs_with_zero_packet_loss_and_positive_throughput() {
        let dir = std::env::temp_dir().join(format!("penelope-tri-metrics-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rep = run_benchmark(&dir, 120, 8).unwrap();
        assert_eq!(rep.frames, 120);
        assert_eq!(rep.journaled_frames, 8);
        assert_eq!(rep.packet_loss_count, 0);
        assert!(rep.raw_frames_per_sec > 0.0 && rep.mpsc_frames_per_sec > 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
