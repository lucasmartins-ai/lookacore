//! Regression tests for running `lkc` inside git hooks (pre-commit / pre-push) where git exports
//! `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, and `GIT_CONFIG_PARAMETERS`.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

const GIT_ENV_CLEAR: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_PREFIX",
    "GIT_SUPER_PREFIX",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

fn git_cmd() -> Command {
    let mut cmd = Command::new("git");
    for k in GIT_ENV_CLEAR {
        cmd.env_remove(k);
    }
    cmd
}

fn lkc_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lkc"));
    for k in GIT_ENV_CLEAR {
        cmd.env_remove(k);
    }
    cmd
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_cmd()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git failed to spawn");
    assert!(
        out.status.success(),
        "git -C {} {:?} failed: {}",
        dir.display(),
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn temp_dir(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("looka-hook-env-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn verify_base_in_linked_worktree_with_git_hook_env_attributes_base_and_preserves_head() {
    let tmp = temp_dir("worktree");
    let repo = tmp.join("repo");
    let wt = tmp.join("wt");
    let hooks = tmp.join("hooks");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&hooks).unwrap();

    // Failing post-checkout hook: must never fire during baseline clone/checkout even when passed via GIT_CONFIG_PARAMETERS.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let pc = hooks.join("post-checkout");
        std::fs::write(&pc, "#!/bin/sh\necho POST_CHECKOUT_FIRED >&2\nexit 42\n").unwrap();
        std::fs::set_permissions(&pc, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Minimal Node project: always fails on src/old.js; also fails on src/app.js when `a === 99`.
    std::fs::write(
        repo.join("package.json"),
        r#"{"name":"hook-env-test","type":"module","scripts":{"test":"node check.test.js"}}"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("check.test.js"),
        "import { a } from './src/app.js';\nconsole.error('src/old.js:1:1: error TS2322: pre-existing failure');\nif (a === 99) console.error('src/app.js:1:1: error TS2322: introduced failure');\nprocess.exit(1);\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/old.js"), "export const x = 1;\n").unwrap();
    std::fs::write(repo.join("src/app.js"), "export const a = 1;\n").unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "base"]);

    // Linked worktree with a committed harmless edit on a feature branch.
    git(&repo, &["worktree", "add", "-q", "-b", "feat/release", wt.to_str().unwrap()]);
    std::fs::write(wt.join("src/app.js"), "export const a = 2;\n").unwrap();
    git(&wt, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qam", "harmless"]);

    let wt_git_dir = git(&wt, &["rev-parse", "--absolute-git-dir"]);
    let wt_index = Path::new(&wt_git_dir).join("index");
    let cfg_param = format!("'core.hooksPath={}'", hooks.display());

    let run_verify = || {
        let out = lkc_cmd()
            .args(["verify", "--base", "main", "--kinds", "test", "--root", wt.to_str().unwrap(), "--json"])
            .env("GIT_DIR", &wt_git_dir)
            .env("GIT_WORK_TREE", &wt)
            .env("GIT_INDEX_FILE", &wt_index)
            .env("GIT_CONFIG_PARAMETERS", &cfg_param)
            .output()
            .expect("lkc failed to spawn");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!stderr.contains("POST_CHECKOUT_FIRED"), "caller hook ran in baseline clone:\n{stderr}");
        let report: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!("invalid json ({e}):\nstdout: {stdout}\nstderr: {stderr}");
        });
        (out.status.code(), report)
    };

    // 1. Harmless edit: base failure is pre-existing (0 introduced), worktree HEAD/index intact.
    let (code, ok) = run_verify();
    assert_eq!((code, &ok["introduced"]), (Some(0), &Value::from(0)), "{ok}");
    assert!(ok.to_string().contains("\"preexisting\":true"), "{ok}");
    assert_eq!(git(&wt, &["symbolic-ref", "HEAD"]), "refs/heads/feat/release");
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");

    // 2. Clear cached baseline and introduce a new diagnostic on feat/release: proves a fresh baseline
    //    checks out `main`, not feature HEAD, even while HEAD holds the new failure.
    let _ = std::fs::remove_dir_all(wt.join(".looka/baseline"));
    std::fs::write(wt.join("src/app.js"), "export const a = 99;\n").unwrap();
    git(&wt, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qam", "break"]);
    let (code, bad) = run_verify();
    assert_eq!((code, &bad["introduced"]), (Some(1), &Value::from(1)), "{bad}");
    let diags = bad["results"][0]["diagnostics"].as_array().expect("diagnostics array");
    let old_d = diags.iter().find(|d| d["message"] == "pre-existing failure").expect("pre-existing diag");
    let new_d = diags.iter().find(|d| d["message"] == "introduced failure").expect("introduced diag");
    assert_eq!(old_d["preexisting"], Value::Bool(true), "{bad}");
    assert_ne!(new_d["preexisting"], Value::Bool(true), "{bad}");
    assert_eq!(git(&wt, &["symbolic-ref", "HEAD"]), "refs/heads/feat/release");
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn impact_changed_preserves_precommit_git_index_file() {
    let tmp = temp_dir("index");
    let repo = tmp.join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/staged.js"), "export const v = 1;\n").unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "base"]);

    let repo_git_dir = git(&repo, &["rev-parse", "--absolute-git-dir"]);
    let alt_index = Path::new(&repo_git_dir).join("index.precommit");
    std::fs::copy(Path::new(&repo_git_dir).join("index"), &alt_index).unwrap();

    // Stage a new blob into the alternate index ONLY; default index and working tree stay at HEAD.
    let blob_out = git_cmd()
        .arg("-C")
        .arg(&repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(b"export const v = 2;\n")?;
            c.wait_with_output()
        })
        .unwrap();
    assert!(blob_out.status.success());
    let blob_sha = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();
    let upd = git_cmd()
        .arg("-C")
        .arg(&repo)
        .env("GIT_INDEX_FILE", &alt_index)
        .args(["update-index", "--cacheinfo", &format!("100644,{blob_sha},src/staged.js")])
        .output()
        .unwrap();
    assert!(upd.status.success(), "{}", String::from_utf8_lossy(&upd.stderr));

    // Pre-commit runs with GIT_DIR pointing at repo and GIT_INDEX_FILE pointing at the temp commit index.
    let out = lkc_cmd()
        .args(["impact", "--changed", "--root", repo.to_str().unwrap(), "--json"])
        .env("GIT_DIR", ".git")
        .env("GIT_INDEX_FILE", &alt_index)
        .output()
        .expect("lkc failed to spawn");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["targets"], serde_json::json!(["src/staged.js"]), "{val}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn impact_base_supports_separate_git_dir_and_work_tree_without_dot_git() {
    let tmp = temp_dir("separate");
    let git_dir = tmp.join("meta.git");
    let work_tree = tmp.join("tree");
    std::fs::create_dir_all(&work_tree).unwrap();

    let run_sep = |args: &[&str]| {
        let out = git_cmd()
            .env("GIT_DIR", &git_dir)
            .env("GIT_WORK_TREE", &work_tree)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    run_sep(&["init", "-q", "-b", "main"]);
    std::fs::write(work_tree.join("app.js"), "export const x = 1;\n").unwrap();
    run_sep(&["add", "."]);
    run_sep(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "base"]);
    std::fs::write(work_tree.join("app.js"), "export const x = 2;\n").unwrap();
    run_sep(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qam", "edit"]);
    assert!(!work_tree.join(".git").exists());

    let out = lkc_cmd()
        .args(["impact", "--base", "HEAD~1", "--root", work_tree.to_str().unwrap(), "--json"])
        .env("GIT_DIR", &git_dir)
        .env("GIT_WORK_TREE", &work_tree)
        .output()
        .expect("lkc failed to spawn");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["targets"], serde_json::json!(["app.js"]), "{val}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn impact_base_ignores_foreign_git_dir_env() {
    let tmp = temp_dir("foreign");
    let repo_a = tmp.join("repo-a");
    let repo_b = tmp.join("repo-b");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();

    std::fs::write(repo_a.join("a.js"), "export const a = 1;\n").unwrap();
    git(&repo_a, &["init", "-q", "-b", "main"]);
    git(&repo_a, &["add", "."]);
    git(&repo_a, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "init-a"]);
    let a_git_dir = git(&repo_a, &["rev-parse", "--absolute-git-dir"]);

    std::fs::write(repo_b.join("b.js"), "export const b = 1;\n").unwrap();
    git(&repo_b, &["init", "-q", "-b", "main"]);
    git(&repo_b, &["add", "."]);
    git(&repo_b, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "init-b"]);
    std::fs::write(repo_b.join("b.js"), "export const b = 2;\n").unwrap();
    git(&repo_b, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qam", "edit-b"]);

    let out = lkc_cmd()
        .args(["impact", "--base", "HEAD~1", "--root", repo_b.to_str().unwrap(), "--json"])
        .env("GIT_DIR", &a_git_dir)
        .env("GIT_WORK_TREE", &repo_a)
        .output()
        .expect("lkc failed to spawn");

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["targets"], serde_json::json!(["b.js"]), "{val}");

    let _ = std::fs::remove_dir_all(&tmp);
}
