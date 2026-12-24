//! CLI entrypoint for `penelope design`: WDS/2 spec compiler, 6-axis UI gate,
//! persistent taste-memory / Bradley-Terry ranker, and ScreenCodec critique plans.

use penelope_core::aesthetic::{
    self, AuditOptions, TasteComparison, TasteDecisionInput, ARCHETYPES,
};
use penelope_core::config::Ctx;
use std::path::Path;

pub enum DesignExit {
    Ok(String),
    GateFailed(String),
}

pub fn usage() -> &'static str {
    "usage: penelope design <spec|check|taste|critique> ...\n\
  spec \"<goal>\" [--mode auto|app-ui|scroll-editorial|3d-web-stage|remotion-motion] [--project ID] [--json [--full]]\n\
  check <path> [--strict] [--min-score 85] [--allow-cdn] [--json]\n\
  taste show [--project ID] [--json]\n\
  taste like [--archetype ID] [--polarity dark|light] [--note TEXT] [--project ID] [--json]\n\
  taste avoid [--pattern NAME] [--archetype ID] [--note TEXT] [--project ID] [--json]\n\
  taste compare -a ID -b ID [--winner a|b|tie|ID] [--project ID] [--json]\n\
  taste rank [--project ID] [--json]\n\
  taste reset [--project ID] [--json]\n\
  critique <path> [--url HTTP_URL] [--allow-cdn] [--json]"
}

fn flag_val<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn require_flag<'a>(args: &'a [String], key: &str) -> Result<Option<&'a str>, String> {
    if let Some(i) = args.iter().position(|a| a == key) {
        let val = args
            .get(i + 1)
            .filter(|v| !v.starts_with('-'))
            .map(String::as_str)
            .ok_or_else(|| format!("missing value for {key}\n{}", usage()))?;
        Ok(Some(val))
    } else {
        Ok(None)
    }
}

fn positional_words(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if value_flags.contains(&a) {
            if i + 1 >= args.len() {
                return Err(format!("missing value for {a}\n{}", usage()));
            }
            i += 2;
        } else if bool_flags.contains(&a) {
            i += 1;
        } else if a.starts_with('-') {
            return Err(format!("unknown flag '{a}'\n{}", usage()));
        } else {
            out.push(args[i].clone());
            i += 1;
        }
    }
    Ok(out)
}

pub fn run(ctx: &Ctx, args: &[String]) -> Result<DesignExit, String> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if sub.is_empty() || matches!(sub, "-h" | "--help" | "help") {
        return Ok(DesignExit::Ok(usage().to_string()));
    }
    let rest = &args[1..];
    let want_json = rest.iter().any(|a| a == "--json");

    match sub {
        "spec" => {
            let mode = require_flag(rest, "--mode")?.unwrap_or("auto");
            if !matches!(
                mode,
                "auto" | "app-ui" | "scroll-editorial" | "3d-web-stage" | "remotion-motion"
            ) {
                return Err(format!(
                    "invalid --mode '{mode}' (expected auto|app-ui|scroll-editorial|3d-web-stage|remotion-motion)"
                ));
            }
            let project = require_flag(rest, "--project")?.unwrap_or("default");
            let words = positional_words(rest, &["--mode", "--project"], &["--json", "--full"])?;
            let goal = words.join(" ");
            if goal.trim().is_empty() {
                return Err(format!("missing goal for `penelope design spec`\n{}", usage()));
            }
            let mem = aesthetic::load_taste_memory(ctx, project);
            let compiled = aesthetic::compile_design_spec(&goal, Some(&mem), mode);
            let out = if want_json {
                // `compactText` is the whole brief. The structured tree repeats it, so it comes only with --full.
                let mut v = serde_json::to_value(&compiled).unwrap_or_default();
                if !rest.iter().any(|a| a == "--full") {
                    if let Some(o) = v.as_object_mut() {
                        o.remove("spec");
                    }
                }
                serde_json::to_string_pretty(&v).unwrap_or_default()
            } else {
                format!(
                    "{}\n# mode={} stage={} arch={} tokens={}/{}",
                    compiled.compact_text,
                    compiled.mode,
                    compiled.stage,
                    compiled.archetype,
                    compiled.tokens,
                    compiled.max_tokens
                )
            };
            Ok(DesignExit::Ok(out))
        }
        "check" => {
            let strict = rest.iter().any(|a| a == "--strict");
            let allow_external_cdn = rest.iter().any(|a| a == "--allow-cdn");
            let min_score: u32 = match require_flag(rest, "--min-score")? {
                Some(v) => v
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --min-score '{v}' (expected 0..100)"))?
                    .min(100),
                None => 85,
            };
            let words = positional_words(
                rest,
                &["--min-score"],
                &["--strict", "--allow-cdn", "--json"],
            )?;
            let target = words
                .first()
                .map(String::as_str)
                .ok_or_else(|| format!("missing <path> for `penelope design check`\n{}", usage()))?;
            let opts = AuditOptions {
                apca_floor: 60.0,
                allow_external_cdn,
                strict,
            };
            let report = aesthetic::audit_path(Path::new(target), &opts)?;
            let gate_ok = report.blockers == 0
                && report.score >= min_score
                && (!strict || report.passed);
            let out = if want_json {
                serde_json::to_string_pretty(&report).unwrap_or_default()
            } else {
                format!(
                    "{}Threshold: min-score={} strict={} -> {}",
                    report.format_text(),
                    min_score,
                    strict,
                    if gate_ok { "PASS" } else { "FAIL" }
                )
            };
            if gate_ok {
                Ok(DesignExit::Ok(out))
            } else {
                Ok(DesignExit::GateFailed(out))
            }
        }
        "taste" => run_taste(ctx, rest),
        "critique" => {
            let url = require_flag(rest, "--url")?;
            let allow_external_cdn = rest.iter().any(|a| a == "--allow-cdn");
            let words = positional_words(rest, &["--url"], &["--allow-cdn", "--json"])?;
            let target = words
                .first()
                .map(String::as_str)
                .ok_or_else(|| format!("missing <path> for `penelope design critique`\n{}", usage()))?;
            let opts = AuditOptions {
                apca_floor: 60.0,
                allow_external_cdn,
                strict: false,
            };
            let report = aesthetic::audit_path(Path::new(target), &opts)?;
            let plan = aesthetic::build_visual_critique_plan(target, url, &report);
            let out = if want_json {
                serde_json::to_string_pretty(&plan).unwrap_or_default()
            } else {
                plan.format_text()
            };
            Ok(DesignExit::Ok(out))
        }
        other => Err(format!("unknown design subcommand '{other}'\n{}", usage())),
    }
}

fn run_taste(ctx: &Ctx, args: &[String]) -> Result<DesignExit, String> {
    let verb = args.first().map(String::as_str).unwrap_or("show");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let want_json = args.iter().any(|a| a == "--json");
    let project = flag_val(args, "--project").unwrap_or("default");

    match verb {
        "show" => {
            let _ = positional_words(rest, &["--project"], &["--json"])?;
            let mem = aesthetic::load_taste_memory(ctx, project);
            let out = if want_json {
                serde_json::to_string_pretty(&mem).unwrap_or_default()
            } else {
                format!(
                    "Taste Memory (project={})\n  polarity: {}\n  preferred_archetypes: {}\n  archetype_history: {}\n  avoided_patterns: {}\n  comparisons: {} · decisions: {}",
                    mem.project_id,
                    mem.polarity,
                    if mem.preferred_archetypes.is_empty() { "-".into() } else { mem.preferred_archetypes.join(", ") },
                    if mem.archetype_history.is_empty() { "-".into() } else { mem.archetype_history.join(" -> ") },
                    if mem.avoided_patterns.is_empty() { "-".into() } else { mem.avoided_patterns.join(", ") },
                    mem.comparisons.len(),
                    mem.decisions.len()
                )
            };
            Ok(DesignExit::Ok(out))
        }
        "like" => {
            let _ = positional_words(
                rest,
                &["--project", "--archetype", "--polarity", "--note"],
                &["--json"],
            )?;
            let archetype = require_flag(rest, "--archetype")?.map(str::to_string);
            let polarity = require_flag(rest, "--polarity")?.map(str::to_string);
            if let Some(ref pol) = polarity {
                if !matches!(pol.as_str(), "dark" | "light") {
                    return Err(format!("invalid --polarity '{pol}' (expected dark|light)"));
                }
            }
            let note = require_flag(rest, "--note")?.unwrap_or("").to_string();
            if archetype.is_none() && polarity.is_none() && note.is_empty() {
                return Err("`taste like` requires at least one of --archetype, --polarity, or --note".to_string());
            }
            let mem = aesthetic::record_taste_decision(
                ctx,
                project,
                TasteDecisionInput {
                    archetype,
                    polarity,
                    liked: true,
                    note,
                    ..Default::default()
                },
            )?;
            let out = if want_json {
                serde_json::to_string_pretty(&mem).unwrap_or_default()
            } else {
                format!(
                    "Recorded preference (project={}, polarity={}, preferred=[{}], decisions={})",
                    mem.project_id,
                    mem.polarity,
                    mem.preferred_archetypes.join(", "),
                    mem.decisions.len()
                )
            };
            Ok(DesignExit::Ok(out))
        }
        "avoid" => {
            let _ = positional_words(
                rest,
                &["--project", "--pattern", "--archetype", "--note"],
                &["--json"],
            )?;
            let pattern = require_flag(rest, "--pattern")?.map(str::to_string);
            let archetype = require_flag(rest, "--archetype")?.map(str::to_string);
            let note = require_flag(rest, "--note")?.unwrap_or("").to_string();
            if pattern.is_none() && archetype.is_none() {
                return Err("`taste avoid` requires --pattern NAME or --archetype ID".to_string());
            }
            let mem = aesthetic::record_taste_decision(
                ctx,
                project,
                TasteDecisionInput {
                    archetype,
                    liked: false,
                    avoided: pattern,
                    note,
                    ..Default::default()
                },
            )?;
            let out = if want_json {
                serde_json::to_string_pretty(&mem).unwrap_or_default()
            } else {
                format!(
                    "Recorded avoidance (project={}, avoided=[{}], decisions={})",
                    mem.project_id,
                    mem.avoided_patterns.join(", "),
                    mem.decisions.len()
                )
            };
            Ok(DesignExit::Ok(out))
        }
        "compare" => {
            let _ = positional_words(
                rest,
                &["--project", "-a", "-b", "--winner", "--note"],
                &["--json"],
            )?;
            let a = require_flag(rest, "-a")?
                .ok_or_else(|| "missing -a ID for `taste compare`".to_string())?
                .to_string();
            let b = require_flag(rest, "-b")?
                .ok_or_else(|| "missing -b ID for `taste compare`".to_string())?
                .to_string();
            let winner = require_flag(rest, "--winner")?.unwrap_or("tie").to_string();
            let note = require_flag(rest, "--note")?.unwrap_or("").to_string();
            let mem = aesthetic::record_taste_decision(
                ctx,
                project,
                TasteDecisionInput {
                    liked: true,
                    comparison: Some(TasteComparison {
                        a,
                        b,
                        winner,
                        weight: None,
                        prob_a: None,
                    }),
                    note,
                    ..Default::default()
                },
            )?;
            let out = if want_json {
                serde_json::to_string_pretty(&mem).unwrap_or_default()
            } else {
                format!(
                    "Recorded comparison (project={}, comparisons={})",
                    mem.project_id,
                    mem.comparisons.len()
                )
            };
            Ok(DesignExit::Ok(out))
        }
        "rank" => {
            let _ = positional_words(rest, &["--project"], &["--json"])?;
            let mem = aesthetic::load_taste_memory(ctx, project);
            let items: Vec<String> = ARCHETYPES.iter().map(|a| a.id.to_string()).collect();
            let bt = aesthetic::bradley_terry_rank(&mem.comparisons, &items);
            let out = if want_json {
                serde_json::to_string_pretty(&bt).unwrap_or_default()
            } else {
                let mut s = format!("Bradley-Terry Ranking (project={}, comparisons={}):\n", mem.project_id, mem.comparisons.len());
                for (idx, row) in bt.ranking.iter().enumerate() {
                    s.push_str(&format!(
                        "  {}. {:<22} elo={:<7.1} win_rate={:.3} games={}\n",
                        idx + 1,
                        row.id,
                        row.elo,
                        row.win_rate,
                        row.comparisons
                    ));
                }
                s
            };
            Ok(DesignExit::Ok(out))
        }
        "reset" => {
            let _ = positional_words(rest, &["--project"], &["--json"])?;
            let mem = aesthetic::reset_taste_memory(ctx, project)?;
            let out = if want_json {
                serde_json::to_string_pretty(&mem).unwrap_or_default()
            } else {
                format!("Reset taste memory for project '{}'", mem.project_id)
            };
            Ok(DesignExit::Ok(out))
        }
        other => Err(format!("unknown taste subcommand '{other}'\n{}", usage())),
    }
}
