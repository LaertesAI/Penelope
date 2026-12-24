//! Integration tests for `penelope design` (spec, check, taste, critique).

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn project(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("penelope-design-cli-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join(".penelope")).unwrap();
    d.canonicalize().unwrap()
}

fn run_design(dir: &PathBuf, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_penelope"))
        .args(["--root", dir.join(".penelope").to_str().unwrap(), "design"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn design_spec_compiles_wds2_within_budget_and_validates_mode() {
    let dir = project("spec");
    let (code, out, err) = run_design(
        &dir,
        &[
            "spec",
            "Build a 3D WebGL telemetry globe",
            "--mode",
            "3d-web-stage",
            "--project",
            "globe",
            "--json",
        ],
    );
    assert_eq!(code, 0, "stderr={err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["schema"], "WDS/2");
    assert_eq!(v["mode"], "3d-web-stage");
    assert_eq!(v["stage"], "tauri_preview_local_server");
    assert_eq!(v["fitsBudget"], true);
    assert!(v["tokens"].as_u64().unwrap() <= 280);
    // The default output holds the brief once: the same facts as a JSON tree would double the prompt.
    assert!(v["compactText"].as_str().unwrap().contains("WDS/3"), "{out}");
    assert!(v.get("spec").is_none(), "{out}");
    let (code, full, _) = run_design(&dir, &["spec", "Build a 3D WebGL telemetry globe", "--json", "--full"]);
    assert_eq!(code, 0);
    assert!(serde_json::from_str::<Value>(&full).unwrap()["spec"]["tokens"].is_object(), "{full}");

    let (bad_code, _, bad_err) = run_design(&dir, &["spec", "test", "--mode", "bogus"]);
    assert_eq!(bad_code, 2);
    assert!(bad_err.contains("invalid --mode"), "{bad_err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn design_check_passes_clean_site_and_exits_nonzero_on_blockers() {
    let dir = project("check");
    let clean_dir = dir.join("clean");
    fs::create_dir_all(&clean_dir).unwrap();
    fs::write(
        clean_dir.join("index.html"),
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Clean Studio</title>
  <style>
    *, *::before, *::after { box-sizing: border-box; }
    :root { --bg: #0E0E11; --fg: #F4F2EE; --cta-bg: #B5471D; --cta-fg: #FFFFFF; }
    body { color: var(--fg); background: var(--bg); font-size: 14px; line-height: 1.55; margin: 0; }
    h1 { font-size: 36px; color: var(--fg); background: var(--bg); }
    .btn { color: var(--cta-fg); background: var(--cta-bg); min-height: 40px; padding: 8px 16px; border-radius: 8px; transition: transform 200ms cubic-bezier(0.22,1,0.36,1); }
    .btn:focus-visible { outline: 2px solid #E0784B; }
    @media (prefers-reduced-motion: reduce) { .btn { transition: none; } }
  </style>
</head>
<body>
  <main>
    <h1>Telemetry Console</h1>
    <img src="chart.png" alt="Throughput chart">
    <button class="btn" type="button">Inspect</button>
  </main>
</body>
</html>
"#,
    )
    .unwrap();

    let (ok_code, ok_out, ok_err) = run_design(
        &dir,
        &["check", clean_dir.to_str().unwrap(), "--min-score", "85", "--strict", "--json"],
    );
    assert_eq!(ok_code, 0, "stdout={ok_out}\nstderr={ok_err}");
    let v: Value = serde_json::from_str(&ok_out).unwrap();
    assert_eq!(v["passed"], true);
    assert_eq!(v["blockers"], 0);
    assert!(v["score"].as_u64().unwrap() >= 85);

    let bad_file = dir.join("bad.html");
    fs::write(
        &bad_file,
        r#"<!doctype html>
<html><body>
  <script src="https://cdn.example.com/lib.js"></script>
  <button onclick="x()" style="border-radius: 9999px; color: #777; background: #666">Go</button>
</body></html>"#,
    )
    .unwrap();

    let (fail_code, fail_out, _) = run_design(&dir, &["check", bad_file.to_str().unwrap(), "--json"]);
    assert_eq!(fail_code, 1, "expected gate failure exit 1, stdout={fail_out}");
    let fv: Value = serde_json::from_str(&fail_out).unwrap();
    assert_eq!(fv["passed"], false);
    assert!(fv["blockers"].as_u64().unwrap() >= 3);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn design_taste_commands_persist_and_rank() {
    let dir = project("taste");

    let (c1, o1, e1) = run_design(
        &dir,
        &[
            "taste",
            "like",
            "--archetype",
            "obsidian-precision",
            "--polarity",
            "dark",
            "--note",
            "crisp layout",
            "--project",
            "studio",
        ],
    );
    assert_eq!(c1, 0, "{o1} {e1}");
    assert!(dir.join(".penelope/taste-memory.json").exists());

    let (c2, _, e2) = run_design(
        &dir,
        &[
            "taste",
            "avoid",
            "--pattern",
            "pill-999px",
            "--project",
            "studio",
        ],
    );
    assert_eq!(c2, 0, "{e2}");

    let (c3, _, e3) = run_design(
        &dir,
        &[
            "taste",
            "compare",
            "-a",
            "obsidian-precision",
            "-b",
            "warm-atelier",
            "--winner",
            "a",
            "--project",
            "studio",
        ],
    );
    assert_eq!(c3, 0, "{e3}");

    let (c4, o4, e4) = run_design(&dir, &["taste", "rank", "--project", "studio", "--json"]);
    assert_eq!(c4, 0, "{e4}");
    let rank: Value = serde_json::from_str(&o4).unwrap();
    assert_eq!(rank["ranking"][0]["id"], "obsidian-precision");

    let (c5, o5, e5) = run_design(&dir, &["taste", "show", "--project", "studio", "--json"]);
    assert_eq!(c5, 0, "{e5}");
    let mem: Value = serde_json::from_str(&o5).unwrap();
    assert_eq!(mem["polarity"], "dark");
    assert_eq!(mem["avoidedPatterns"][0], "pill-999px");

    let (c6, o6, e6) = run_design(&dir, &["taste", "reset", "--project", "studio", "--json"]);
    assert_eq!(c6, 0, "{e6}");
    let reset: Value = serde_json::from_str(&o6).unwrap();
    assert_eq!(reset["decisions"].as_array().unwrap().len(), 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn design_critique_outputs_desktop_and_mobile_viewports_and_patches() {
    let dir = project("critique");
    let page = dir.join("page.html");
    fs::write(
        &page,
        "<!doctype html><html><body><img src=\"x.png\"></body></html>",
    )
    .unwrap();

    let (code, out, err) = run_design(
        &dir,
        &[
            "critique",
            page.to_str().unwrap(),
            "--url",
            "http://127.0.0.1:4173",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let plan: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(plan["url"], "http://127.0.0.1:4173");
    assert_eq!(plan["viewports"][0]["width"], 1440);
    assert_eq!(plan["viewports"][0]["height"], 900);
    assert_eq!(plan["viewports"][1]["width"], 390);
    assert_eq!(plan["viewports"][1]["height"], 844);
    assert!(!plan["patches"].as_array().unwrap().is_empty());
    assert!(!plan["screencodecSteps"].as_array().unwrap().is_empty());

    let _ = fs::remove_dir_all(&dir);
}
