use crate::tools::{default_tools, SpillStore, ToolRegistry};
use crate::types::ToolError;
use serde_json::{json, Value};
use std::{fs, path::Path, sync::Arc};
use tempfile::tempdir;

fn write(root: &Path, path: &str, content: impl AsRef<[u8]>) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

async fn run(tools: &ToolRegistry, name: &str, args: Value) -> String {
    tools
        .get(name)
        .unwrap()
        .execute(args)
        .await
        .unwrap()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

#[tokio::test]
async fn search_lines_list_files_and_find_names() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(root, "src/App.rs", "first\r\nTODO(42)\r\n");
    write(root, "src/other.rs", "other\n");
    write(root, "binary", b"\0TODO(42)\n");
    let tools = default_tools(root.into(), &[], 120, &[], None);
    let line = "src/App.rs:2:TODO(42)";
    assert_eq!(
        run(
            &tools,
            "rg",
            json!({"pattern": "^todo\\(\\d+\\)$", "ignore_case": true})
        )
        .await,
        line
    );
    assert_eq!(
        run(
            &tools,
            "rg",
            json!({"pattern": "TODO(", "fixed_strings": true, "path": "src/App.rs"})
        )
        .await,
        line
    );
    assert_eq!(
        run(&tools, "rg", json!({"glob": "src/**/*.rs"})).await,
        "src/App.rs\nsrc/other.rs"
    );
    assert_eq!(
        run(&tools, "fd", json!({"pattern": "^app\\."})).await,
        "src/App.rs"
    );
    assert_eq!(run(&tools, "fd", json!({"pattern": "^src$"})).await, "src/");
    assert_eq!(
        run(
            &tools,
            "fd",
            json!({"pattern": "^app", "ignore_case": false})
        )
        .await,
        "No matches."
    );
}

#[tokio::test]
async fn recursive_and_scoped_search_obey_workspace_ignore_files() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for path in [
        "src/a/keep.rs",
        "src/a/skip.rs",
        "src/b/ok.rs",
        "src/b/generated.rs",
        "src/b/.hidden.rs",
        "src/b/fd-only.rs",
        "src/b/rg-only.rs",
        "src/b/.git/meta.rs",
        "src/b/.clausura/archive.rs",
    ] {
        write(root, path, "");
    }
    write(root, ".gitignore", "generated.rs\n");
    write(root, "src/a/.gitignore", "*.rs\n");
    write(root, "src/.ignore", "!keep.rs\n");
    write(root, ".rgignore", "fd-only.rs\n");
    write(root, ".fdignore", "rg-only.rs\n");
    let tools = default_tools(root.into(), &[], 120, &[], None);
    assert_eq!(
        run(&tools, "rg", json!({"path": "src", "glob": "*.rs"})).await,
        "src/a/keep.rs\nsrc/b/ok.rs\nsrc/b/rg-only.rs"
    );
    assert_eq!(
        run(
            &tools,
            "fd",
            json!({"path": "src", "glob": "*.rs", "hidden": true})
        )
        .await,
        "src/a/keep.rs\nsrc/b/.hidden.rs\nsrc/b/fd-only.rs\nsrc/b/ok.rs"
    );
    for name in ["rg", "fd"] {
        let tool = tools.get(name).unwrap();
        for path in ["../", "src/b/.git", "src/b/.clausura/archive.rs"] {
            assert!(matches!(
                tool.execute(json!({"path": path})).await,
                Err(ToolError::SandboxViolation(_))
            ));
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn search_skips_symlinks_including_ignore_files() {
    use std::os::unix::fs::symlink;
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("repo");
    write(&root, "visible", "colour");
    write(tmp.path(), "outside/note", "colour");
    write(tmp.path(), "outside/rules", "visible");
    symlink(tmp.path().join("outside/rules"), root.join(".gitignore")).unwrap();
    symlink(tmp.path().join("outside/note"), root.join("linked-file")).unwrap();
    symlink(tmp.path().join("outside"), root.join("linked-dir")).unwrap();
    let tools = default_tools(root, &[], 120, &[], None);
    assert_eq!(
        run(&tools, "rg", json!({"pattern": "colour", "hidden": true})).await,
        "visible:1:colour"
    );
    assert_eq!(run(&tools, "fd", json!({"hidden": true})).await, "visible");
    for name in ["rg", "fd"] {
        assert!(matches!(
            tools
                .get(name)
                .unwrap()
                .execute(json!({"path": "linked-dir"}))
                .await,
            Err(ToolError::SandboxViolation(_))
        ));
    }
}

#[tokio::test]
async fn result_limits_errors_and_spills() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(root, "a", "hit\nhit\n");
    write(root, "b", "hit\n");
    let spill = Arc::new(SpillStore::new(root.into(), "search").with_token_budget(1000));
    let tools = default_tools(root.into(), &[], 120, &[], Some(spill));
    let limited = run(&tools, "rg", json!({"pattern": "hit", "max_results": 2})).await;
    assert_eq!(limited.lines().count(), 3);
    assert!(limited.starts_with("a:1:hit\na:2:hit\n..."));
    assert_eq!(run(&tools, "fd", json!({"max_results": 2})).await, "a\nb");
    for args in [
        json!({"max_results": 0}),
        json!({"pattern": "("}),
        json!({"glob": "["}),
    ] {
        assert!(tools.get("rg").unwrap().execute(args).await.is_err());
    }
    write(root, "wide", "界".repeat(800));
    let output = run(&tools, "rg", json!({"path": "wide", "pattern": "界"})).await;
    let archive = ".clausura/archives/tool-output-search-1.txt";
    assert!(output.contains(archive));
    assert_eq!(
        fs::read_to_string(root.join(archive)).unwrap(),
        format!("wide:1:{}", "界".repeat(800))
    );
}
