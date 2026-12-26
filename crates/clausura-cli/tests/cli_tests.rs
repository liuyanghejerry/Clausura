use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn test_help_output() {
    let mut cmd = Command::cargo_bin("clausura").unwrap();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Run a Clausura task"))
        .stdout(predicate::str::contains("Manage checkpoints"));
}

#[test]
fn test_run_help() {
    let mut cmd = Command::cargo_bin("clausura").unwrap();
    cmd.args(["run", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--config"))
        .stdout(predicate::str::contains("--model"))
        .stdout(predicate::str::contains("--vendor"))
        .stdout(predicate::str::contains("--dry-run"))
        .stdout(predicate::str::contains("--base"));
}

#[test]
fn test_run_dry_run() {
    let mut cmd = Command::cargo_bin("clausura").unwrap();
    cmd.args(["run", "--dry-run"]).assert().failure();
}

#[test]
fn test_snapshot_help() {
    let mut cmd = Command::cargo_bin("clausura").unwrap();
    cmd.args(["snapshot", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("list"))
        .stdout(predicate::str::contains("show"))
        .stdout(predicate::str::contains("delete"));
}

#[test]
fn test_snapshot_list() {
    let mut cmd = Command::cargo_bin("clausura").unwrap();
    cmd.args(["snapshot", "list"]).assert().success();
}

#[test]
fn test_eval_help() {
    let mut cmd = Command::cargo_bin("clausura").unwrap();
    cmd.args(["eval", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--config"))
        .stdout(predicate::str::contains("--baseline"))
        .stdout(predicate::str::contains("--runs"));
}

#[test]
fn test_eval_missing_key_fails_loud() {
    let tmp = std::env::temp_dir().join(format!("clausura-eval-smoke-{}", std::process::id()));
    let mut cmd = Command::cargo_bin("clausura").unwrap();
    cmd.args([
        "eval",
        "--config",
        "../../eval/eval.yaml",
        "--scenario",
        "security-basics",
        "--out-dir",
        tmp.to_str().unwrap(),
    ])
    .env_remove("CLAUSURA_API_KEY")
    .assert()
    .failure()
    .stderr(predicate::str::contains("Missing API key"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn test_init_scaffolds_rust_project_and_validates() {
    let tmp = std::env::temp_dir().join(format!("clausura-init-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

    Command::cargo_bin("clausura")
        .unwrap()
        .args([
            "init",
            "--workspace",
            tmp.to_str().unwrap(),
            "--with-workflow",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains("Rust project"));

    assert!(tmp.join(".clausura.yaml").exists());
    assert!(tmp.join(".clausura/skills/rust-review/SKILL.md").exists());
    assert!(tmp.join(".github/workflows/clausura.yml").exists());

    // Generated config must validate cleanly.
    Command::cargo_bin("clausura")
        .unwrap()
        .args([
            "run",
            "--config",
            tmp.join(".clausura.yaml").to_str().unwrap(),
            "--workspace",
            tmp.to_str().unwrap(),
            "--validate-config",
        ])
        .assert()
        .success();

    // Second run without --force refuses to overwrite.
    Command::cargo_bin("clausura")
        .unwrap()
        .args(["init", "--workspace", tmp.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicate::str::contains("already exists"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn pricing_lists_the_offline_snapshot_and_notice() {
    for (args, required) in [
        (vec!["pricing"], "openrouter"),
        (vec!["pricing", "--vendor", "openai"], "gpt-5.4-mini"),
        (
            vec!["pricing", "--license"],
            "Copyright (c) 2025 models.dev",
        ),
    ] {
        Command::cargo_bin("clausura")
            .unwrap()
            .args(args)
            .assert()
            .success()
            .stdout(predicate::str::contains(required));
    }
}

#[test]
fn pricing_dry_run_uses_the_effective_endpoint_and_model_without_a_key() {
    let run = || {
        let mut cmd = Command::cargo_bin("clausura").unwrap();
        cmd.env_clear().args([
            "run",
            "--config",
            "../../examples/usd-budget.yaml",
            "--dry-run",
        ]);
        cmd
    };
    run()
        .assert()
        .success()
        .stderr(predicate::str::contains("Run budget: $0.5"))
        .stderr(predicate::str::contains("gpt-5.4-mini"))
        .stderr(predicate::str::contains("Models.dev"));
    run()
        .env("CLAUSURA_MAX_COST_USD", "0.25")
        .env("CLAUSURA_MODEL", "deepseek-flash")
        .env("CLAUSURA_VENDOR", "deepseek")
        .assert()
        .success()
        .stderr(predicate::str::contains("Run budget: $0.25"))
        .stderr(predicate::str::contains("Review deepseek-flash"));
    run()
        .env("CLAUSURA_BASE_URL", "https://gateway.example/v1")
        .assert()
        .code(3)
        .stderr(predicate::str::contains("task.pricing"));
    run()
        .args(["--vendor", "openrouter", "--model", "openai/gpt-5.4-mini"])
        .assert()
        .success()
        .stderr(predicate::str::contains("usage.cost"));
}

#[test]
fn test_check_staged_fast_passes_on_empty_index_without_polluting_worktree() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();

    // Initialize a real git repo with one committed file and zero staged edits.
    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
    ] {
        assert!(std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(root)
        .args(["add", "Cargo.toml"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(root)
        .args(["commit", "-m", "init"])
        .status()
        .unwrap()
        .success());

    Command::cargo_bin("clausura")
        .unwrap()
        .args(["init", "--workspace", root.to_str().unwrap()])
        .assert()
        .success();

    Command::cargo_bin("clausura")
        .unwrap()
        .env_remove("CLAUSURA_API_KEY")
        .args([
            "check",
            "--config",
            root.join(".clausura.yaml").to_str().unwrap(),
            "--workspace",
            root.to_str().unwrap(),
            "--staged",
            "--format",
            "json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"status\": \"complete\""))
        .stdout(predicate::str::contains("\"findings_count\": 0"))
        .stderr(predicate::str::contains("No staged changes"));

    assert!(
        !root.join("clausura-output.sarif").exists(),
        "clausura check without --output must not pollute workspace with SARIF"
    );
}

#[test]
fn test_publish_dry_run_reconstructs_sarif_fixes_and_overview() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();

    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
    ] {
        assert!(std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn run() {\n    old();\n}\n").unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(root)
        .args(["add", "."])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(root)
        .args(["commit", "-m", "base"])
        .status()
        .unwrap()
        .success());

    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn run() {\n    unsafe_call();\n}\n",
    )
    .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(root)
        .args(["add", "."])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(root)
        .args(["commit", "-m", "change"])
        .status()
        .unwrap()
        .success());

    let sarif_path = root.join("review.sarif");
    let sarif_json = serde_json::json!({
        "version": "2.1.0",
        "runs": [{
            "tool": { "driver": { "name": "Clausura", "rules": [{"id": "unsafe-call"}] } },
            "results": [{
                "ruleId": "unsafe-call",
                "level": "error",
                "message": { "text": "Replace unsafe_call with safe_call" },
                "locations": [{
                    "physicalLocation": {
                        "artifactLocation": { "uri": "src/lib.rs" },
                        "region": { "startLine": 2, "endLine": 2 }
                    }
                }],
                "fixes": [{
                    "description": { "text": "Apply suggested fix" },
                    "artifactChanges": [{
                        "artifactLocation": { "uri": "src/lib.rs" },
                        "replacements": [{
                            "deletedRegion": { "startLine": 2, "endLine": 2 },
                            "insertedContent": { "text": "    safe_call();\n" }
                        }]
                    }]
                }]
            }]
        }]
    });
    std::fs::write(
        &sarif_path,
        serde_json::to_string_pretty(&sarif_json).unwrap(),
    )
    .unwrap();

    Command::cargo_bin("clausura")
        .unwrap()
        .args([
            "publish",
            "--sarif",
            sarif_path.to_str().unwrap(),
            "--platform",
            "github",
            "--workspace",
            root.to_str().unwrap(),
            "--base",
            "HEAD~1",
            "--commit",
            "HEAD",
            "--dry-run",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("<!-- clausura-review -->"))
        .stdout(predicate::str::contains("```suggestion"))
        .stderr(predicate::str::contains("1 inline-eligible"));

    // Without `--summary` or embedded Clausura gate metadata, `--review-event auto`
    // must fail closed rather than guessing pass/fail from finding severities.
    Command::cargo_bin("clausura")
        .unwrap()
        .args([
            "publish",
            "--sarif",
            sarif_path.to_str().unwrap(),
            "--platform",
            "github",
            "--workspace",
            root.to_str().unwrap(),
            "--review-event",
            "auto",
            "--dry-run",
        ])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Gate verdict is absent"));
}

#[test]
fn test_plain_check_bypasses_configured_sharding_base() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join(".clausura.yaml"),
        r#"version: "1"
task:
  name: wt-check
  model: gpt-5.4-mini
  vendor: openai
  prompt_template: "Review working tree"
  sharding:
    mode: always
    base: origin/nonexistent-sharding-branch
"#,
    )
    .unwrap();

    // Plain `clausura check` (without `--base`) must NOT attempt to resolve
    // `sharding.base` ("origin/nonexistent-sharding-branch"); with no API key it
    // reaches the single-task provider auth check instead of failing in sharding setup.
    Command::cargo_bin("clausura")
        .unwrap()
        .env_remove("CLAUSURA_API_KEY")
        .args([
            "check",
            "--config",
            root.join(".clausura.yaml").to_str().unwrap(),
            "--workspace",
            root.to_str().unwrap(),
        ])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Checking working tree"))
        .stderr(predicate::str::contains("Sharding setup error").not());
}
