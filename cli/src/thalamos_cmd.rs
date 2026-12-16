//! CLI entrypoint for `penelope thalamos` (Central Content-Addressed Object Store & Versioning).

use penelope_core::config::Ctx;
use penelope_core::thalamos;
use std::path::Path;

fn flag_value<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn store_root(ctx: &Ctx, args: &[String]) -> std::path::PathBuf {
    if let Some(p) = flag_value(args, "--store") {
        return Path::new(p).to_path_buf();
    }
    ctx.root.clone()
}

pub fn usage() -> &'static str {
    "usage: penelope thalamos <init|snapshot|checkout|lease|unlock|gc|status> [--store DIR] [--json]\n\
  init [--max-gb N]                                   initialize central Thalamos CAS store\n\
  snapshot WORKSPACE [DIR] [--author A] [--expected-head H] [--json]\n\
                                                      snapshot workspace with SHA-256 deduplication\n\
  checkout SNAPSHOT_ID TARGET_DIR [--json]            materialize a snapshot into target directory\n\
  lease WORKSPACE PATH HOLDER [--ttl SECS]            acquire soft write lease on relative path\n\
  unlock WORKSPACE PATH HOLDER                        release soft write lease\n\
  gc [--keep N] [--max-gb N] [--json]                 prune unreachable chunks & enforce quota\n\
  status [--json]                                     show store quota, dedup savings & active leases"
}

pub fn run(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let want_json = args.iter().any(|a| a == "--json");
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let root = store_root(ctx, args);

    match sub {
        "init" => {
            let cap = flag_value(args, "--max-gb")
                .and_then(|s| s.parse::<u64>().ok())
                .map(|gb| gb.saturating_mul(1024 * 1024 * 1024));
            let cfg = thalamos::init(&root, cap)?;
            if want_json {
                Ok(serde_json::to_string_pretty(&cfg).unwrap_or_default())
            } else {
                Ok(format!(
                    "Thalamos initialized at {} (quota: {:.1} GiB, temp TTL: {}h)",
                    root.join("thalamos").display(),
                    cfg.max_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    cfg.temp_ttl_secs / 3600
                ))
            }
        }
        "snapshot" => {
            let ws = args
                .get(1)
                .filter(|s| !s.starts_with('-'))
                .ok_or_else(|| format!("missing WORKSPACE\n{}", usage()))?;
            let dir = args
                .get(2)
                .filter(|s| !s.starts_with('-'))
                .map(Path::new)
                .unwrap_or_else(|| Path::new("."));
            let author = flag_value(args, "--author").unwrap_or("local");
            let expected = flag_value(args, "--expected-head");
            let res = thalamos::snapshot_dir(&root, ws, dir, author, expected)?;
            if want_json {
                Ok(serde_json::to_string_pretty(&res).unwrap_or_default())
            } else {
                Ok(format!(
                    "Thalamos snapshot {} (ws={} v{}, {} files, +{} new chunks / {} deduped, {} bytes logical)",
                    res.snapshot_id,
                    res.workspace,
                    res.version,
                    res.files_total,
                    res.chunks_written,
                    res.chunks_deduped,
                    res.bytes_logical
                ))
            }
        }
        "checkout" => {
            let snap_id = args
                .get(1)
                .filter(|s| !s.starts_with('-'))
                .ok_or_else(|| format!("missing SNAPSHOT_ID\n{}", usage()))?;
            let target = args
                .get(2)
                .filter(|s| !s.starts_with('-'))
                .ok_or_else(|| format!("missing TARGET_DIR\n{}", usage()))?;
            let rep = thalamos::checkout_snapshot(&root, snap_id, Path::new(target))?;
            if want_json {
                Ok(serde_json::to_string_pretty(&rep).unwrap_or_default())
            } else {
                Ok(format!(
                    "Checked out {} ({} files, {} bytes) -> {}",
                    rep.snapshot_id, rep.files_written, rep.bytes_written, rep.target_dir
                ))
            }
        }
        "lease" => {
            let ws = args.get(1).ok_or_else(|| usage().to_string())?;
            let path = args.get(2).ok_or_else(|| usage().to_string())?;
            let holder = args.get(3).ok_or_else(|| usage().to_string())?;
            let ttl = flag_value(args, "--ttl").and_then(|s| s.parse::<u64>().ok());
            let lease = thalamos::acquire_lease(&root, ws, path, holder, ttl)?;
            Ok(serde_json::to_string_pretty(&lease).unwrap_or_default())
        }
        "unlock" => {
            let ws = args.get(1).ok_or_else(|| usage().to_string())?;
            let path = args.get(2).ok_or_else(|| usage().to_string())?;
            let holder = args.get(3).ok_or_else(|| usage().to_string())?;
            let removed = thalamos::release_lease(&root, ws, path, holder)?;
            Ok(serde_json::json!({"released": removed}).to_string())
        }
        "gc" => {
            let keep = flag_value(args, "--keep")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(5);
            let max_bytes = flag_value(args, "--max-gb")
                .and_then(|s| s.parse::<u64>().ok())
                .map(|gb| gb.saturating_mul(1024 * 1024 * 1024));
            let rep = thalamos::gc(&root, keep, max_bytes)?;
            if want_json {
                Ok(serde_json::to_string_pretty(&rep).unwrap_or_default())
            } else {
                Ok(format!(
                    "Thalamos GC: kept {} snapshots, pruned {}, removed {} orphan chunks, reclaimed {} bytes",
                    rep.snapshots_kept, rep.snapshots_pruned, rep.chunks_removed, rep.bytes_reclaimed
                ))
            }
        }
        "status" => {
            let st = thalamos::status(&root);
            if want_json {
                Ok(serde_json::to_string_pretty(&st).unwrap_or_default())
            } else {
                Ok(format!(
                    "Thalamos CAS: {} objects ({} bytes stored vs {} logical, {:.1}% saved), {} snapshots across {} workspaces",
                    st["objects_count"],
                    st["objects_bytes"],
                    st["logical_head_bytes"],
                    st["dedup_saved_pct"].as_f64().unwrap_or(0.0),
                    st["snapshots_count"],
                    st["workspaces_count"]
                ))
            }
        }
        "--help" | "-h" | "help" => Ok(usage().to_string()),
        other => Err(format!("unknown thalamos subcommand '{other}'\n{}", usage())),
    }
}
