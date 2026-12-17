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
