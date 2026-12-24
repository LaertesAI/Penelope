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
        "set" => cmd_set(ctx, &args[1..]),
        "--help" | "-h" | "help" => Ok(usage().to_string()),
        other => Err(format!("unknown triangle subcommand `{other}`\n{}", usage())),
    }
}

fn usage() -> &'static str {
    "usage: penelope triangle <status|set|bench|run|build|simulate|journal> [--json]\n  status                                show main, weak, worker mode, the four slots & LTP journal health\n  set SLOT VALUE [--effort LEVEL]       set a slot (utis|orchestrator|telemach|nostos) in config.json; VALUE is main, weak,\n                                        a model name (provider of main), local:NAME, an http(s) URL, or auto to clear it;\n                                        the planner takes no local:NAME or URL, utis takes only local values\n  bench [--frames N]                    measure raw codec, bounded mpsc transport & fsync journal throughput\n  run TEXT [--check CMD]                execute live LTP v1 pipeline via Orchestrator + Telemach + Nostos\n  build TEXT [--overwrite] [--check CMD] execute live LTP v2 DAG + skeleton + per-slot pipeline with hard gates\n  simulate TEXT [--fail N]              run bounded LTP v1 Dreieck pipeline (escalates when N > 2)\n  journal [verify]                      replay & verify Merkle lineage on .penelope/triangle/journal.ltp\n  journal export --out FILE.jsonl [--verified-only] [--wash|--no-wash] export verified, PII-scrubbed feedback tuples"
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

const SLOT_NAMES: [&str; 4] = ["utis", "orchestrator", "telemach", "nostos"];
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The value `penelope triangle set SLOT VALUE` writes, or `None` to clear the slot (`auto`, and `deep` for the planner).
/// `main` and `weak` copy that model entry. `local:NAME` and http(s) URLs stay strings, as the router reads them.
/// Any other value is a model name on the provider of `main`. `--effort` replaces the effort of an object.
fn slot_value(ctx: &Ctx, slot: &str, value: &str, effort: Option<&str>) -> Result<Option<serde_json::Value>, String> {
    let v = value.trim();
    if v.is_empty() {
        return Err("missing VALUE".to_string());
    }
    let is_url = v.starts_with("http://") || v.starts_with("https://");
    if v.eq_ignore_ascii_case("auto") || (slot == "orchestrator" && v.eq_ignore_ascii_case("deep")) {
        return Ok(None);
    }
    // The core reads any orchestrator string as a model name on the provider of `main`.
    if slot == "orchestrator" && (v.starts_with("local:") || is_url || v == "fast" || v.starts_with("cloud:")) {
        return Err(format!("the planner takes main, weak, auto or a model name of the main provider; `{v}` is a worker endpoint"));
    }
    // Utis is the local privacy filter in front of every cloud call. It never runs on a cloud model.
    if slot == "utis" {
        let loopback = ["http://127.0.0.1", "https://127.0.0.1", "http://localhost", "https://localhost", "http://[::1]", "https://[::1]"];
        let local = v.starts_with("local:") || loopback.iter().any(|p| v.starts_with(p));
        if !local {
            return Err(format!("utis stays local: use auto, local:NAME or a 127.0.0.1/localhost URL, not `{v}`"));
        }
    }
    if v.starts_with("local:") || is_url {
        if effort.is_some() {
            return Err(format!("--effort needs a cloud model; `{v}` is a local slot"));
        }
        return Ok(Some(json!(v)));
    }
    let mut obj = match v {
        "main" | "weak" => {
            let src = &ctx.cfg[v];
            if !src.is_object() || src["model"].as_str().map(str::trim).unwrap_or("").is_empty() {
                return Err(format!("`{v}` has no model in config.json; set it first with penelope provider use NAME --role {v}"));
            }
            src.clone()
        }
        model => {
            let mut o = if ctx.cfg["main"].is_object() { ctx.cfg["main"].clone() } else { json!({}) };
            o["model"] = json!(model);
            if let Some(m) = o.as_object_mut() {
                m.remove("label");
                m.remove("effort");
            }
            o
        }
    };
    if let Some(e) = effort {
        obj["effort"] = json!(e);
    }
    Ok(Some(obj))
}

fn cmd_set(ctx: &Ctx, rest: &[String]) -> Result<String, String> {
    let effort = flag_value(rest, "--effort");
    if effort.is_none() && rest.iter().any(|a| a == "--effort") {
        return Err(format!("--effort needs a level ({})", EFFORTS.join(", ")));
    }
    if let Some(e) = effort {
        if !EFFORTS.contains(&e) {
            return Err(format!("unknown effort `{e}` (use {})", EFFORTS.join(", ")));
        }
    }
    let joined = collect_positional(rest, &["--effort"], &[]);
    let words: Vec<&str> = joined.split_whitespace().collect();
    let (slot, value) = match words.as_slice() {
        [slot, value] => (slot.to_ascii_lowercase(), *value),
        _ => return Err(format!("usage: penelope triangle set SLOT VALUE [--effort LEVEL]\n{}", usage())),
    };
    if !SLOT_NAMES.contains(&slot.as_str()) {
        return Err(format!("unknown slot `{slot}` (use {})", SLOT_NAMES.join(", ")));
    }
    let new = slot_value(ctx, &slot, value, effort)?;
    let mut c = ctx.clone();
    if !c.cfg["triangle"].is_object() {
        c.cfg["triangle"] = json!({});
    }
    if !c.cfg["triangle"]["slots"].is_object() {
        c.cfg["triangle"]["slots"] = json!({});
    }
    let slots = c.cfg["triangle"]["slots"].as_object_mut().expect("slots is an object");
    match &new {
        Some(v) => { slots.insert(slot.clone(), v.clone()); }
        None => { slots.remove(&slot); }
    }
    penelope_core::config::save_paths(&c, &[&["triangle", "slots", slot.as_str()]])?;
    let role = TriangleRole::from_name(&slot).expect("known slot name");
    Ok(format!("Triangle slot {slot}: {}. Saved in {}.", slot_text(&c, role), c.root.join("config.json").display()))
}

/// One model entry (`main`, `weak` or a slot object) as `model (kind, effort)`. Empty when it names no model.
fn model_text(v: &serde_json::Value) -> String {
    let model = v["model"].as_str().map(str::trim).unwrap_or("");
    if model.is_empty() {
        return String::new();
    }
    let mut extra: Vec<&str> = Vec::new();
    if let Some(k) = v["kind"].as_str().filter(|s| !s.is_empty()) { extra.push(k); }
    let effort = v["effort"].as_str().filter(|s| !s.is_empty()).map(|e| format!("effort {e}"));
    let mut out = model.to_string();
    let mut parts: Vec<String> = extra.into_iter().map(String::from).collect();
    if let Some(e) = effort { parts.push(e); }
    if !parts.is_empty() { out.push_str(&format!(" ({})", parts.join(", "))); }
    out
}

/// What a slot runs on, for the status. A slot written as an object (`{"kind","model","effort"}`) shows its model.
/// The planner without an entry plans on `roles.deep`, else on `main`, and says so.
fn slot_text(ctx: &Ctx, role: TriangleRole) -> String {
    let raw = &ctx.cfg["triangle"]["slots"][role.as_str()];
    if raw.is_object() {
        let t = model_text(raw);
        if !t.is_empty() { return t; }
    }
    let spec = resolve_slot(ctx, role);
    if role == TriangleRole::Orchestrator && spec == "deep" {
        let main = model_text(&ctx.cfg["main"]);
        return format!("main: {}", if main.is_empty() { "?".to_string() } else { main });
    }
    spec
}

fn cmd_status(ctx: &Ctx, want_json: bool) -> Result<String, String> {
    let store_dir = ctx.root.join("triangle");
    let slot = |role: TriangleRole, stateless: bool| {
        let raw = &ctx.cfg["triangle"]["slots"][role.as_str()];
        json!({ "model": slot_text(ctx, role), "config": if raw.is_null() { serde_json::Value::Null } else { raw.clone() },
                "budget_tokens": role.context_budget_tokens(), "stateless": stateless })
    };
    let slots = json!({
        "utis": slot(TriangleRole::Utis, true),
        "orchestrator": slot(TriangleRole::Orchestrator, false),
        "telemach": slot(TriangleRole::Telemach, true),
        "nostos": slot(TriangleRole::Nostos, true),
    });
    let worker_mode = ctx.cfg["triangle"]["worker_mode"].as_str().unwrap_or("ask").to_string();
    let main_text = model_text(&ctx.cfg["main"]);
    let weak_text = model_text(&ctx.cfg["weak"]);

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
            "main": ctx.cfg["main"].clone(),
            "weak": ctx.cfg["weak"].clone(),
            "worker_mode": worker_mode,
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
        "Laertes Triangle (LTP v2 · max_local_retries=1 · scope=single-slot)\n  Main:               {}\n  Weak (worker):      {}\n  Worker mode:        {}\n  Utis (Privacy):     {} (1k stateless)\n  Orchestrator:       {} (200k stateful head)\n  Telemach (Surgeon): {} (4k stateless)\n  Nostos (Tools):     {} (1k stateless)\n  Journal:            {} records (Merkle lineage: {})\n  Change a slot:      penelope triangle set SLOT VALUE [--effort LEVEL]\n",
        if main_text.is_empty() { "not set" } else { main_text.as_str() },
        if weak_text.is_empty() { "not set (main finishes alone)" } else { weak_text.as_str() },
        worker_mode,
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
        // The gate hands the command to `cmd /C` on Windows, which knows no single quotes: the check is a file there.
        std::fs::write(dir.join("check_ok.py"), "import calc\nassert calc.add(1, 2) == 3\n").unwrap();
        std::fs::write(dir.join("check_bad.py"), "import calc\nassert calc.add(1, 2) == 99\n").unwrap();
        let pass_cfg = build_ltp_v2_config(true, Some("python3 check_ok.py"));
        let pass_gate = penelope_core::triangle::gate::run_module_gate_with_check(
            &dir,
            &skel,
            pass_cfg.external_check_cmd.as_deref(),
        );
        assert!(pass_gate.passed, "expected --check gate to pass: {}", pass_gate.output);

        let fail_cfg = build_ltp_v2_config(false, Some("python3 check_bad.py"));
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

    #[test]
    fn set_writes_slots_and_status_shows_them() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("penelope-tri-set-{nanos}"));
        let root = dir.join(".penelope");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("config.json"), r#"{"main": {"kind": "claude-cli", "model": "sonnet", "effort": "high"},
            "weak": {"kind": "claude-cli", "model": "haiku", "effort": "low", "pinned": true}}"#).unwrap();
        let ctx = penelope_core::config::load(&root);

        let st: Value = serde_json::from_str(&run(&ctx, &["status".into(), "--json".into()]).unwrap()).unwrap();
        assert_eq!(st["slots"]["orchestrator"]["model"], "main: sonnet (claude-cli, effort high)");
        assert_eq!(st["weak"]["model"], "haiku");
        assert_eq!(st["worker_mode"], "ask");

        let said = run(&ctx, &["set".into(), "orchestrator".into(), "weak".into(), "--effort".into(), "medium".into()]).unwrap();
        assert!(said.contains("haiku (claude-cli, effort medium)"), "{said}");
        let disk: Value = serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
        assert_eq!(disk["triangle"]["slots"]["orchestrator"]["model"], "haiku");
        assert_eq!(disk["triangle"]["slots"]["orchestrator"]["effort"], "medium");
        assert_eq!(disk["main"]["model"], "sonnet", "other keys stay");

        let ctx = penelope_core::config::load(&root);
        let text = run(&ctx, &["status".into()]).unwrap();
        assert!(text.contains("Orchestrator:       haiku (claude-cli, effort medium)"), "{text}");
        assert!(text.contains("Weak (worker):      haiku (claude-cli, effort low)"), "{text}");

        run(&ctx, &["set".into(), "telemach".into(), "local:telemach".into()]).unwrap();
        run(&ctx, &["set".into(), "nostos".into(), "opus".into()]).unwrap();
        let disk: Value = serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
        assert_eq!(disk["triangle"]["slots"]["telemach"], "local:telemach");
        assert_eq!(disk["triangle"]["slots"]["nostos"]["model"], "opus");
        assert_eq!(disk["triangle"]["slots"]["nostos"]["kind"], "claude-cli");
        assert!(disk["triangle"]["slots"]["nostos"].get("effort").is_none());

        let ctx = penelope_core::config::load(&root);
        run(&ctx, &["set".into(), "orchestrator".into(), "auto".into()]).unwrap();
        let disk: Value = serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
        assert!(disk["triangle"]["slots"].get("orchestrator").is_none());
        assert_eq!(disk["triangle"]["slots"]["telemach"], "local:telemach");

        assert!(run(&ctx, &["set".into(), "planner".into(), "weak".into()]).unwrap_err().contains("unknown slot"));
        assert!(run(&ctx, &["set".into(), "nostos".into(), "weak".into(), "--effort".into(), "huge".into()]).unwrap_err().contains("unknown effort"));
        assert!(run(&ctx, &["set".into(), "telemach".into(), "local:telemach".into(), "--effort".into(), "low".into()]).unwrap_err().contains("cloud model"));
        assert!(run(&ctx, &["set".into(), "nostos".into()]).unwrap_err().contains("usage"));
        assert!(run(&ctx, &["set".into(), "orchestrator".into(), "local:telemach".into()]).unwrap_err().contains("planner"));
        assert!(run(&ctx, &["set".into(), "orchestrator".into(), "https://x.test/v1".into()]).unwrap_err().contains("planner"));
        assert!(run(&ctx, &["set".into(), "utis".into(), "sonnet".into()]).unwrap_err().contains("utis stays local"));
        assert!(run(&ctx, &["set".into(), "utis".into(), "https://api.example.com/v1".into()]).unwrap_err().contains("utis stays local"));
        run(&ctx, &["set".into(), "utis".into(), "http://127.0.0.1:11437/v1".into()]).unwrap();
        run(&ctx, &["set".into(), "orchestrator".into(), "weak".into()]).unwrap();
        let ctx = penelope_core::config::load(&root);
        run(&ctx, &["set".into(), "orchestrator".into(), "deep".into()]).unwrap();
        let disk: Value = serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
        assert!(disk["triangle"]["slots"].get("orchestrator").is_none(), "deep clears the planner slot");
        assert_eq!(disk["triangle"]["slots"]["utis"], "http://127.0.0.1:11437/v1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
