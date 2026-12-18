//! CLI & TUI entrypoints for the Laertes-Dreieck (`LTP v1`) orchestrator pipeline.

use penelope_core::config::Ctx;
use penelope_core::triangle::metrics::run_benchmark;
use penelope_core::triangle::pipeline::{LiveWorkerBackend, SimulatorBackend, TrianglePipeline, TriangleRunResult};
use penelope_core::triangle::roles::{resolve_slot, TriangleRole};
use penelope_core::triangle::store::{ArtifactStore, LtpJournal};
use serde_json::json;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn run(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let want_json = args.iter().any(|a| a == "--json");
    let sub = args.first().map(String::as_str).unwrap_or("status");

    match sub {
        "status" => cmd_status(ctx, want_json),
        "bench" => {
            let frames = flag_value(args, "--frames")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(5_000)
                .clamp(100, 200_000);
            cmd_bench(frames, want_json)
        }
        "simulate" => {
            let fail_local = flag_value(args, "--fail")
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(0);
            let task = collect_positional(&args[1..], &["--fail"], &[]);
            let task_str = if task.is_empty() {
                "smoke check parser.rs".to_string()
            } else {
                task
            };
            cmd_simulate(ctx, &task_str, fail_local, want_json)
        }
        "run" => {
            let check_cmd = parse_check_flag(&args[1..])?;
            let task = collect_positional(&args[1..], &["--check"], &[]);
            if task.trim().is_empty() {
                return Err(format!("missing task text for `penelope triangle run`\n{}", usage()));
            }
            cmd_run(ctx, &task, check_cmd, want_json)
        }
        "build" => {
            let (task, overwrite, check_cmd) = parse_build_args(&args[1..])?;
            cmd_build(ctx, &task, overwrite, check_cmd, want_json)
        }
        "journal" => cmd_journal(ctx, &args[1..], want_json),
        "--help" | "-h" | "help" => Ok(usage().to_string()),
        other => Err(format!("unknown triangle subcommand `{other}`\n{}", usage())),
    }
}

fn usage() -> &'static str {
    "usage: penelope triangle <status|bench|run|build|simulate|journal> [--json]\n  status                                show configured Utis/Orchestrator/Telemach/Nostos slots & LTP journal health\n  bench [--frames N]                    measure raw codec, bounded mpsc transport & fsync journal throughput\n  run TEXT [--check CMD]                execute live LTP v1 pipeline via Orchestrator + Telemach + Nostos\n  build TEXT [--overwrite] [--check CMD] execute live LTP v2 DAG + skeleton + per-slot pipeline with hard gates\n  simulate TEXT [--fail N]              run bounded LTP v1 Dreieck pipeline (escalates when N > 2)\n  journal [verify]                      replay & verify Merkle lineage on .penelope/triangle/journal.ltp\n  journal export --out FILE.jsonl [--verified-only] [--wash|--no-wash] export verified, PII-scrubbed feedback tuples"
}

fn flag_value<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    for (i, a) in args.iter().enumerate() {
        if a == key {
            return args.get(i + 1).map(String::as_str);
        }
        if let Some(val) = a.strip_prefix(&prefix) {
            return Some(val);
        }
    }
    None
}

fn parse_check_flag<'a>(args: &'a [String]) -> Result<Option<&'a str>, String> {
    for (i, a) in args.iter().enumerate() {
        if a == "--check" {
            let val = args
                .get(i + 1)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("missing command value for `--check`\n{}", usage()))?;
            return Ok(Some(val));
        }
        if let Some(val) = a.strip_prefix("--check=") {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Err(format!("missing command value for `--check`\n{}", usage()));
            }
            return Ok(Some(trimmed));
        }
    }
    Ok(None)
}

fn parse_build_args<'a>(args: &'a [String]) -> Result<(String, bool, Option<&'a str>), String> {
    let overwrite = args.iter().any(|a| a == "--overwrite");
    let check_cmd = parse_check_flag(args)?;
    let task = collect_positional(args, &["--check"], &["--overwrite"]);
    if task.trim().is_empty() {
        return Err(format!("missing task text for `penelope triangle build`\n{}", usage()));
    }
    Ok((task, overwrite, check_cmd))
}

fn collect_positional(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> String {
    let mut parts = Vec::new();
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if value_flags.contains(&a.as_str()) {
            skip_next = true;
            continue;
        }
        if value_flags
            .iter()
            .any(|f| a.starts_with(f) && a.as_bytes().get(f.len()) == Some(&b'='))
        {
            continue;
        }
        if a == "--json" || bool_flags.contains(&a.as_str()) {
            continue;
        }
        parts.push(a.as_str());
    }
    parts.join(" ")
}

fn cmd_status(ctx: &Ctx, want_json: bool) -> Result<String, String> {
    let store_dir = ctx.root.join("triangle");
    let slots = json!({
        "utis": { "model": resolve_slot(ctx, TriangleRole::Utis), "budget_tokens": TriangleRole::Utis.context_budget_tokens(), "stateless": true },
        "orchestrator": { "model": resolve_slot(ctx, TriangleRole::Orchestrator), "budget_tokens": TriangleRole::Orchestrator.context_budget_tokens(), "stateless": false },
        "telemach": { "model": resolve_slot(ctx, TriangleRole::Telemach), "budget_tokens": TriangleRole::Telemach.context_budget_tokens(), "stateless": true },
        "nostos": { "model": resolve_slot(ctx, TriangleRole::Nostos), "budget_tokens": TriangleRole::Nostos.context_budget_tokens(), "stateless": true },
    });

    let journal_path = store_dir.join("journal.ltp");
    let (records, lineage_ok) = if journal_path.exists() {
        let store = ArtifactStore::open(&store_dir)?;
        let entries = store.journal().replay_and_recover()?;
        let ok = LtpJournal::verify_lineage(&entries).is_ok();
        (entries.len(), ok)
    } else {
        (0, true)
    };
    let last_metrics: Option<penelope_core::triangle::metrics::TriangleMetrics> =
        std::fs::read(store_dir.join("last_metrics.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok());

    if want_json {
        return Ok(serde_json::to_string_pretty(&json!({
            "protocol": "LTP v2",
            "preset": "laertes-triangle",
            "max_hops": 6,
            "max_local_retries": 1,
            "escalation_scope": "single-slot",
            "slots": slots,
            "journal_records": records,
            "lineage_ok": lineage_ok,
            "local_slots_passed": last_metrics.as_ref().map(|m| m.local_slots_passed).unwrap_or(0),
            "micro_repaired_slots": last_metrics.as_ref().map(|m| m.micro_repaired_slots).unwrap_or(0),
            "escalated_slots": last_metrics.as_ref().map(|m| m.escalated_slots).unwrap_or(0),
            "local_tokens": last_metrics.as_ref().map(|m| m.local_tokens_used).unwrap_or(0),
            "cloud_tokens": last_metrics.as_ref().map(|m| m.cloud_tokens_used).unwrap_or(0),
            "saved_pct": last_metrics.as_ref().map(|m| m.saved_pct).unwrap_or(0.0),
        }))
        .unwrap_or_default());
    }
    Ok(format!(
        "Laertes-Dreieck (LTP v2 · max_local_retries=1 · scope=single-slot)\n  Utis (Privacy):     {} (1k stateless)\n  Orchestrator:       {} (200k stateful head)\n  Telemach (Surgeon): {} (4k stateless)\n  Nostos (Tools):     {} (1k stateless)\n  Journal:            {} records (Merkle lineage: {})\n",
        slots["utis"]["model"].as_str().unwrap_or("local:utis"),
        slots["orchestrator"]["model"].as_str().unwrap_or("deep"),
        slots["telemach"]["model"].as_str().unwrap_or("local:telemach"),
        slots["nostos"]["model"].as_str().unwrap_or("local:nostos"),
        records,
        if lineage_ok { "ok" } else { "corrupt" }
    ))
}

fn cmd_bench(frames: usize, want_json: bool) -> Result<String, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("penelope-tri-bench-{nanos}"));
    let rep = run_benchmark(&dir, frames, 25);
    let _ = std::fs::remove_dir_all(&dir);
    let rep = rep?;
    if want_json {
        return Ok(serde_json::to_string_pretty(&rep).unwrap_or_default());
    }
    Ok(format!(
        "LTP v1 Benchmark ({} frames)\n  Raw Codec:   {:.0} frames/s ({:.2} ms, p50={:.2} us, p99={:.2} us)\n  MPSC Pipe:   {:.0} frames/s ({:.2} ms)\n  Disk Sync:   {:.0} frames/s ({} records, {:.2} ms)\n  Packet Loss: {}\n",
        rep.frames,
        rep.raw_frames_per_sec,
        rep.raw_elapsed_ms,
        rep.p50_frame_us,
        rep.p99_frame_us,
        rep.mpsc_frames_per_sec,
        rep.mpsc_elapsed_ms,
        rep.journaled_frames_per_sec,
        rep.journaled_frames,
        rep.journaled_elapsed_ms,
        rep.packet_loss_count
    ))
}

fn format_run_result(res: &TriangleRunResult, want_json: bool) -> String {
    if want_json {
        return serde_json::to_string_pretty(res).unwrap_or_default();
    }
    format!(
        "{}\n  Cloud tokens: {} (baseline {}, saved {} / {:.1}%)\n  Local tokens: {} · Hops: {} · Retries: {} · Sisyphus: {} · Cascade: {} · Speculate hits: {} · Loss: {}\n",
        res.summary,
        res.metrics.cloud_tokens_used,
        res.metrics.monolith_baseline_tokens,
        res.metrics.saved_tokens,
        res.metrics.saved_pct,
        res.metrics.local_tokens_used,
        res.metrics.hops,
        res.metrics.local_retries,
        res.metrics.sisyphus_interventions,
        res.metrics.cascade_escalations,
        res.metrics.speculate_hits,
        res.metrics.packet_loss_count
    )
}

fn cmd_run(ctx: &Ctx, task: &str, check_cmd: Option<&str>, want_json: bool) -> Result<String, String> {
    let store_dir = ctx.root.join("triangle");
    let pipe = TrianglePipeline::open(&store_dir)?;
    let backend = Arc::new(LiveWorkerBackend::from_ctx(ctx, check_cmd.map(str::to_string)));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let task_id = format!("tri-{}", nanos % 1_000_000);
    let res = pipe.run(backend, &task_id, json!({ "task": task }))?;
    Ok(format_run_result(&res, want_json))
}

fn build_ltp_v2_config(
    overwrite: bool,
    check_cmd: Option<&str>,
) -> penelope_core::triangle::pipeline::LtpV2Config {
    let mut cfg = penelope_core::triangle::pipeline::LtpV2Config::default();
    cfg.initial_temperature = 0.0;
    cfg.micro_repair_temperature = 0.25;
    cfg.max_local_retries = 2;
    cfg.overwrite_existing_files = overwrite;
    cfg.external_check_cmd = check_cmd
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    cfg
}

fn cmd_build(ctx: &Ctx, task: &str, overwrite: bool, check_cmd: Option<&str>, want_json: bool) -> Result<String, String> {
    use penelope_core::triangle::backend::HttpOpenAiBackend;

    let store_dir = ctx.root.join("triangle");
    let pipe = TrianglePipeline::open(&store_dir)?;
    let backend = HttpOpenAiBackend::from_ctx(ctx);
    let work_root = penelope_core::config::workspace_root(ctx);
    let cfg = build_ltp_v2_config(overwrite, check_cmd);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let task_id = format!("v2-{}", nanos % 1_000_000);
    let res = pipe.plan_and_run_v2(&backend, &work_root, &task_id, json!({ "task": task }), &cfg)?;
    Ok(format_run_result(&res, want_json))
}

fn cmd_simulate(ctx: &Ctx, task: &str, fail_local_attempts: u8, want_json: bool) -> Result<String, String> {
    let store_dir = ctx.root.join("triangle");
    let pipe = TrianglePipeline::open(&store_dir)?;
    let sim = Arc::new(SimulatorBackend {
        fail_local_attempts,
        logits: None,
        repeat_identical_error: fail_local_attempts > 2,
    });
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let task_id = format!("sim-{}", nanos % 1_000_000);
    let res = pipe.run(sim, &task_id, json!({ "task": task }))?;
    Ok(format_run_result(&res, want_json))
}

fn cmd_journal(ctx: &Ctx, rest: &[String], want_json: bool) -> Result<String, String> {
    let store_dir = ctx.root.join("triangle");
    let store = ArtifactStore::open(&store_dir)?;
    if rest.first().map(String::as_str) == Some("export") {
        let out_path = flag_value(rest, "--out")
            .ok_or_else(|| "missing `--out FILE.jsonl` for `penelope triangle journal export`".to_string())?;
        let verified_only = !rest.iter().any(|a| a == "--all");
        let wash_pii = !rest.iter().any(|a| a == "--no-wash");
        let stats = store.journal().export_verified_jsonl(
            &store,
            std::path::Path::new(out_path),
            verified_only,
            wash_pii,
        )?;
        if want_json {
            return Ok(serde_json::to_string_pretty(&stats).unwrap_or_default());
        }
        return Ok(format!(
            "Exported {} verified feedback tuples ({} skipped unverified, {} PII/secret redactions) to {}.\n",
            stats.exported_records, stats.skipped_unverified, stats.pii_redactions, out_path
        ));
    }
    let entries = store.journal().replay_and_recover()?;
    LtpJournal::verify_lineage(&entries)?;
    if want_json {
        return Ok(serde_json::to_string_pretty(&json!({
            "records": entries.len(),
            "lineage_verified": true,
        }))
        .unwrap_or_default());
    }
    Ok(format!(
        "LTP Journal verified: {} complete frames, Merkle lineage intact.\n",
        entries.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn cli_status_bench_simulate_and_journal_json_work_end_to_end() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("penelope-tri-cli-{nanos}"));
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let ctx = penelope_core::config::load(&dir.join(".penelope"));

        let st: Value = serde_json::from_str(&run(&ctx, &["status".into(), "--json".into()]).unwrap()).unwrap();
        assert_eq!(st["protocol"], "LTP v2");
        assert_eq!(st["max_local_retries"], 1);
        assert_eq!(st["escalation_scope"], "single-slot");
        assert_eq!(st["slots"]["telemach"]["budget_tokens"], 4096);

        let b: Value = serde_json::from_str(&run(&ctx, &["bench".into(), "--frames".into(), "200".into(), "--json".into()]).unwrap()).unwrap();
        assert_eq!(b["frames"], 200);
        assert_eq!(b["packet_loss_count"], 0);

        let sim: Value = serde_json::from_str(&run(&ctx, &["simulate".into(), "fix".into(), "tests".into(), "--fail".into(), "1".into(), "--json".into()]).unwrap()).unwrap();
        assert_eq!(sim["metrics"]["succeeded"], true);
        assert_eq!(sim["metrics"]["local_retries"], 1);
        assert_eq!(sim["metrics"]["packet_loss_count"], 0);

        let j: Value = serde_json::from_str(&run(&ctx, &["journal".into(), "verify".into(), "--json".into()]).unwrap()).unwrap();
        assert_eq!(j["lineage_verified"], true);
        assert!(j["records"].as_u64().unwrap() >= 4);

        let exp_path = dir.join("export.jsonl");
        let exp: Value = serde_json::from_str(
            &run(
                &ctx,
                &[
                    "journal".into(),
                    "export".into(),
                    "--out".into(),
                    exp_path.to_string_lossy().into(),
                    "--verified-only".into(),
                    "--wash".into(),
                    "--json".into(),
                ],
            )
            .unwrap(),
        )
        .unwrap();
        assert!(exp["total_frames"].as_u64().unwrap() >= 4);
        assert!(exp_path.is_file());

        let err = run(&ctx, &["run".into()]).unwrap_err();
        assert!(err.contains("missing task text"), "{err}");
        let live = LiveWorkerBackend::from_ctx(&ctx, Some("true".into()));
        assert_eq!(live.telemach_model["slot"], "local:telemach");
        assert_eq!(live.nostos_model["slot"], "local:nostos");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_subcommand_wires_check_and_overwrite_flags_into_v2_config_and_gate() {
        let args: Vec<String> = vec![
            "create".into(),
            "calc.py".into(),
            "--overwrite".into(),
            "--check".into(),
            "python3 -c 'import calc; assert calc.add(1, 2) == 3'".into(),
            "--json".into(),
        ];
        let (task, overwrite, check_cmd) = parse_build_args(&args).unwrap();
        assert_eq!(task, "create calc.py");
        assert!(overwrite);
        assert_eq!(
            check_cmd,
            Some("python3 -c 'import calc; assert calc.add(1, 2) == 3'")
        );

        let cfg = build_ltp_v2_config(overwrite, check_cmd);
        assert!(cfg.overwrite_existing_files);
        assert_eq!(
            cfg.external_check_cmd.as_deref(),
            Some("python3 -c 'import calc; assert calc.add(1, 2) == 3'")
        );

        let eq_args: Vec<String> = vec!["--check=true".into(), "fix".into(), "mod.rs".into()];
        let (eq_task, eq_over, eq_chk) = parse_build_args(&eq_args).unwrap();
        assert_eq!(eq_task, "fix mod.rs");
        assert!(!eq_over);
        assert_eq!(eq_chk, Some("true"));

        let missing_val: Vec<String> = vec!["fix".into(), "mod.rs".into(), "--check".into()];
        let err = parse_build_args(&missing_val).unwrap_err();
        assert!(err.contains("missing command value for `--check`"), "{err}");

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("penelope-tri-build-check-{nanos}"));
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        std::fs::write(dir.join("calc.py"), "def add(a, b):\n    return a + b\n").unwrap();
        let ctx = penelope_core::config::load(&dir.join(".penelope"));

        let skel = penelope_core::triangle::slots::ModuleSkeleton {
            file_path: "calc.py".into(),
            header_imports: String::new(),
            skeleton_code: String::new(),
            slots: Vec::new(),
            rules: String::new(),
            module_integration_test: String::new(),
        };
        let pass_gate = penelope_core::triangle::gate::run_module_gate_with_check(
            &dir,
            &skel,
            cfg.external_check_cmd.as_deref(),
        );
        assert!(pass_gate.passed, "expected --check gate to pass: {}", pass_gate.output);

        let fail_cfg = build_ltp_v2_config(false, Some("python3 -c 'import calc; assert calc.add(1, 2) == 99'"));
        let fail_gate = penelope_core::triangle::gate::run_module_gate_with_check(
            &dir,
            &skel,
            fail_cfg.external_check_cmd.as_deref(),
        );
        assert!(!fail_gate.passed, "expected failing --check gate to fail");

        let miss_task = run(&ctx, &["build".into(), "--overwrite".into()]).unwrap_err();
        assert!(miss_task.contains("missing task text"), "{miss_task}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
