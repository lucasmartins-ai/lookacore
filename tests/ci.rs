//! `lkc ci` against a real Docker daemon. lkc is a binary crate, so the modules under test are compiled in here.
//! Every test prints `skipped: docker is not running` and returns when `docker info` fails.
#[allow(dead_code)]
#[path = "../src/ci_run.rs"]
mod ci_run;
#[allow(dead_code)]
#[path = "../src/ci_steps.rs"]
mod ci_steps;
#[allow(dead_code)]
#[path = "../src/expr.rs"]
mod expr;
#[allow(dead_code)]
#[path = "../src/safe.rs"]
mod safe;
#[allow(dead_code)]
#[path = "../src/workflow.rs"]
mod workflow;
#[allow(dead_code)]
#[path = "../src/yaml.rs"]
mod yaml;

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use workflow::{Leg, Step, StepKind};

fn docker_up() -> bool {
    let up = Command::new("docker").arg("info").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !up {
        println!("skipped: docker is not running");
    }
    up
}

fn docker(args: &[&str]) -> String {
    let o = Command::new("docker").args(args).output().unwrap();
    assert!(o.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn left_over(run_id: &str) -> String {
    docker(&["ps", "-aq", "--filter", &format!("label=lkc.ci={run_id}")])
}

fn git(dir: &Path, args: &[&str]) {
    // no global hooks: the dev machine's call the installed lkc
    let o = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

/// `fixtures/ci-mini` committed in a temp dir, plus an untracked `.env` the workspace must not get.
fn repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lkc-ci-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let src = format!("{}/fixtures/ci-mini", env!("CARGO_MANIFEST_DIR"));
    assert!(Command::new("cp").arg("-R").arg(&src).arg(&dir).status().unwrap().success());
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "init"]);
    std::fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
    dir
}

fn leg_of(dir: &Path) -> Leg {
    let mut legs = workflow::plan(dir, "HEAD", &Map::new(), &Map::new(), Map::new, &mut vec![]).unwrap();
    assert_eq!(legs.len(), 1);
    legs.remove(0)
}

fn run_id(name: &str) -> String {
    format!("t{}-{name}", std::process::id())
}

fn run(name: &str, steps: &[&str], env: &[(&str, &str)]) -> Step {
    let env = env.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
    Step { name: name.into(), id: None, env_keys: vec![], line: 1, kind: StepKind::Run { script: steps.join("\n"), shell: "bash -e {0}".into(), wd: None, env }, continue_on_error: false, timeout: None, warnings: vec![], taint: vec![], setup: None }
}

fn statuses(r: &ci_run::LegResult) -> Vec<&str> {
    r.steps.iter().map(|s| s.status.as_str()).collect()
}

#[test]
fn docker_leg_runs_the_workflow_steps() {
    if !docker_up() {
        return;
    }
    let dir = repo("steps");
    let id = run_id("steps");
    let r = ci_run::run_docker(&dir, "HEAD", &id, 0, &leg_of(&dir), &Map::new());
    assert_eq!(left_over(&id), "", "every container of the run is removed");
    assert_eq!((r.at.as_str(), r.reason.as_deref(), r.image.as_deref()), ("docker", None, Some("buildpack-deps:bookworm")), "{r:?}");
    assert_eq!(statuses(&r), ["passed", "passed", "passed", "passed", "failed", "failed", "not-run"], "{r:#?}");
    assert_eq!((r.steps[4].exit_code, r.steps[4].continue_on_error), (Some(3), true));
    assert_eq!(r.steps[5].exit_code, Some(127));
    assert_eq!(r.steps.iter().map(|s| s.line).collect::<Vec<_>>(), [13, 14, 15, 16, 17, 19, 20]);
    let sha = String::from_utf8(Command::new("git").arg("-C").arg(&dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap();
    let log = r.steps[5].log.clone().unwrap();
    assert_eq!(log, format!(".looka/ci/{}/ci-test-0/6.log", &sha[..12]));
    assert!(std::fs::read_to_string(dir.join(&log)).unwrap().contains("no-such-command: command not found"));
    assert_eq!(r.steps[6].log, None);
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!((&v["where"], &v["jobLine"], &v["steps"][5]["exitCode"]), (&json!("docker"), &json!(4), &json!(127)), "{v}");
    assert!(v["steps"][0]["durationMs"].is_u64() && v["steps"][0]["continueOnError"] == json!(false));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stale_containers_are_removed() {
    if !docker_up() {
        return;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let start = |label: &str, at: u64, pid: Option<u32>| {
        let mut a = ["run", "-d", "--label", &format!("lkc.ci={label}"), "--label", &format!("lkc.ci.started={at}")].map(String::from).to_vec();
        a.extend(pid.map(|p| ["--label".to_string(), format!("lkc.ci.pid={p}")]).into_iter().flatten());
        a.extend(["busybox", "sleep", "600"].map(String::from));
        docker(&a.iter().map(String::as_str).collect::<Vec<_>>())
    };
    let dead = {
        let mut c = Command::new("true").spawn().unwrap();
        c.wait().unwrap();
        c.id()
    };
    let old = start("old", now - 7200, None);
    let dead_owner = start("old", now - 7200, Some(dead));
    let live_owner = start("old", now - 7200, Some(std::process::id()));
    let young = start(&run_id("young"), now, None);
    let dir = repo("stale");
    let mut leg = leg_of(&dir);
    leg.services.clear();
    leg.steps.truncate(1);
    let r = ci_run::run_docker(&dir, "HEAD", &run_id("stale"), 0, &leg, &Map::new());
    assert_eq!(statuses(&r), ["passed"], "{r:?}");
    let alive = |id: &str| !docker(&["ps", "-aq", "--filter", &format!("id={id}")]).is_empty();
    assert!(!alive(&old), "2 h old, no owner pid: an orphan");
    assert!(!alive(&dead_owner), "2 h old, its lkc process is gone");
    assert!(alive(&live_owner), "2 h old but its lkc process still runs: a long leg");
    assert!(alive(&young), "a recent one is another run's");
    docker(&["rm", "-f", &live_owner, &young]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_image_is_not_run() {
    if !docker_up() {
        return;
    }
    let dir = repo("image");
    let mut leg = leg_of(&dir);
    leg.image = Some("node:0-bookworm".into());
    let id = run_id("image");
    let r = ci_run::run_docker(&dir, "HEAD", &id, 0, &leg, &Map::new());
    assert_eq!(r.at, "not-run");
    assert!(r.reason.as_deref().is_some_and(|x| x.starts_with("image: ")), "{r:?}");
    assert!(r.steps.iter().all(|s| s.status == "not-run"), "{r:?}");
    assert_eq!(left_over(&id), "");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An image already here is used as it is, not pulled again: a tag only this host has still runs.
#[test]
fn an_image_already_here_is_not_pulled() {
    if !docker_up() {
        return;
    }
    let tag = format!("lkc-ci-test/local:{}", std::process::id());
    docker(&["tag", "buildpack-deps:bookworm", &tag]);
    let dir = repo("local-image");
    let mut leg = leg_of(&dir);
    leg.services.clear();
    leg.image = Some(tag.clone());
    leg.steps = vec![run("hi", &["echo hi"], &[])];
    let r = ci_run::run_docker(&dir, "HEAD", &run_id("local-image"), 0, &leg, &Map::new());
    docker(&["rmi", &tag]);
    assert_eq!((r.at.as_str(), statuses(&r)), ("docker", vec!["passed"]), "{r:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Building the leg's image counts against its deadline: past it, the leg is not run, and the build doesn't go on.
#[test]
fn an_image_build_past_the_deadline_is_not_run() {
    if !docker_up() {
        return;
    }
    let dir = repo("build-timeout");
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    std::fs::create_dir_all(dir.join(".looka/ci")).unwrap();
    std::fs::write(dir.join(".looka/ci/test.Dockerfile"), format!("FROM buildpack-deps:bookworm\nRUN sleep 30 # {nanos}\n")).unwrap();
    git(&dir, &["add", ".looka/ci/test.Dockerfile"]);
    git(&dir, &["commit", "-q", "-m", "image"]);
    let mut leg = leg_of(&dir);
    leg.services.clear();
    leg.timeout_min = 0;
    leg.steps = vec![run("hi", &["echo hi"], &[])];
    let id = run_id("build-timeout");
    let t = std::time::Instant::now();
    let r = ci_run::run_docker(&dir, "HEAD", &id, 0, &leg, &Map::new());
    assert_eq!((r.at.as_str(), r.reason.as_deref(), statuses(&r)), ("not-run", Some("timeout: image"), vec!["not-run"]), "{r:?}");
    assert!(t.elapsed().as_secs() < 20, "the build was cut short: {:?}", t.elapsed());
    assert_eq!(left_over(&id), "");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parallel_runs_do_not_collide() {
    if !docker_up() {
        return;
    }
    let dir = repo("parallel");
    let mut leg = leg_of(&dir);
    leg.steps.truncate(4); // the passing ones, Postgres on localhost:5432 included
    let runs: Vec<_> = ["p1", "p2"]
        .into_iter()
        .map(|n| {
            let (dir, leg) = (dir.clone(), leg.clone());
            std::thread::spawn(move || ci_run::run_docker(&dir, "HEAD", &run_id(n), 0, &leg, &Map::new()))
        })
        .collect();
    for r in runs.into_iter().map(|t| t.join().unwrap()) {
        assert_eq!((r.at.as_str(), statuses(&r)), ("docker", vec!["passed"; 4]), "{r:#?}");
    }
    assert_eq!(left_over(&run_id("p1")) + &left_over(&run_id("p2")), "");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_commands_carry_over_and_secrets_are_masked() {
    if !docker_up() {
        return;
    }
    let dir = repo("files");
    let mut leg = leg_of(&dir);
    leg.services.clear();
    leg.steps = vec![
        run(
            "set",
            &[
                r#"printf 'ML<<EOF\na\nb\nEOF\nONE=1\n' >> "$GITHUB_ENV""#,
                r#"mkdir -p /opt/lkc && printf '#!/bin/sh\necho hi\n' > /opt/lkc/hello && chmod +x /opt/lkc/hello"#,
                r#"echo /opt/lkc >> "$GITHUB_PATH""#,
                r#"printf 'out<<X\n1\nX\n' >> "$GITHUB_OUTPUT""#,
            ],
            &[],
        ),
        run("use s3cr3t-v4lue", &[r#"test "$ML" = "$(printf 'a\nb')" && test "$ONE" = 1 && test "$CI" = true"#, "hello", r#"echo "tok=$TOK""#], &[("TOK", "s3cr3t-v4lue")]),
        run("bad", &[r#"echo BAD >> "$GITHUB_ENV""#], &[]),
    ];
    let mut secrets = Map::new();
    secrets.insert("TOK".into(), Value::from("s3cr3t-v4lue"));
    let id = run_id("files");
    let r = ci_run::run_docker(&dir, "HEAD", &id, 0, &leg, &secrets);
    assert_eq!(statuses(&r), ["passed", "passed", "failed"], "{r:#?}");
    assert_eq!(r.steps[1].name, "use ***");
    let log = std::fs::read_to_string(dir.join(r.steps[1].log.as_ref().unwrap())).unwrap();
    assert!(log.contains("hi\n") && log.contains("tok=***") && !log.contains("s3cr3t"), "{log}");
    assert_eq!((r.steps[2].exit_code, r.steps[2].reason.as_deref()), (Some(0), Some("GITHUB_ENV: Invalid format 'BAD'")));
    assert_eq!(left_over(&id), "");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_committed_dockerfile_is_built_and_used() {
    if !docker_up() {
        return;
    }
    let dir = repo("dockerfile");
    let df = "FROM buildpack-deps:bookworm\nRUN echo built > /built\n";
    std::fs::create_dir_all(dir.join(".looka/ci")).unwrap();
    std::fs::write(dir.join(".looka/ci/test.Dockerfile"), df).unwrap();
    git(&dir, &["add", ".looka/ci/test.Dockerfile"]);
    git(&dir, &["commit", "-q", "-m", "image"]);
    let mut leg = leg_of(&dir);
    leg.services.clear();
    leg.steps = vec![run("built", &["test -f /built"], &[])];
    let r = ci_run::run_docker(&dir, "HEAD", &run_id("dockerfile"), 0, &leg, &Map::new());
    let mut sha = Command::new("shasum").args(["-a", "256"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut sha.stdin.take().unwrap(), df.as_bytes()).unwrap();
    let hash = String::from_utf8(sha.wait_with_output().unwrap().stdout).unwrap();
    let tag = format!("lkc-ci/lkc-ci-test-{}-dockerfile/test:{}", std::process::id(), &hash[..12]);
    assert_eq!((r.image.as_deref(), statuses(&r)), (Some(tag.as_str()), vec!["passed"]), "{r:?}");
    docker(&["rmi", &tag]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn timeout_fails_the_running_step() {
    if !docker_up() {
        return;
    }
    let dir = repo("timeout");
    let mut leg = leg_of(&dir);
    leg.services.clear();
    leg.timeout_min = 0;
    leg.steps = vec![run("sleep", &["sleep 30"], &[]), run("after", &["echo after"], &[])];
    let id = run_id("timeout");
    let r = ci_run::run_docker(&dir, "HEAD", &id, 0, &leg, &Map::new());
    assert!(r.steps[0].duration_ms < 20_000, "sleep 30 was cut short: {r:?}");
    assert_eq!((r.at.as_str(), r.reason.as_deref()), ("docker", Some("timeout")));
    assert_eq!(statuses(&r), ["failed", "not-run"]);
    assert_eq!((r.steps[0].reason.as_deref(), r.steps[0].timed_out, r.steps[1].timed_out), (Some("timeout"), true, false));
    assert_eq!(left_over(&id), "");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- `lkc ci`, end to end through the CLI ----

/// A repo with `wf` committed as `.github/workflows/ci.yml`, origin `acme/<name>` and an untracked `.env`; and the
/// HOME `lkc ci` reads its secrets file from, beside it.
fn wf_repo(name: &str, wf: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("lkc-ci-test-{}-{name}", std::process::id()));
    let home = dir.with_extension("home");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(dir.join(".github/workflows")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(dir.join(".github/workflows/ci.yml"), wf).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["remote", "add", "origin", &format!("git@github.com:acme/{name}.git")]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "init"]);
    std::fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
    (dir, home)
}

/// `<home>/.config/lkc/ci-secrets/acme/<name>.env`, holding `text`, at `mode`.
fn secrets_file(home: &Path, name: &str, text: &str, mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = home.join(format!(".config/lkc/ci-secrets/acme/{name}.env"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

/// A `gh` first on PATH for `lkc ci` in `home` (`fake_path`), running `script` after it logs its arguments to
/// `<home>/gh.log`: tests never reach the real gh.
fn fake_gh(home: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let bin = home.join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("gh"), format!("#!/bin/sh\necho \"$@\" >> \"$HOME/gh.log\"\n{script}")).unwrap();
    std::fs::set_permissions(bin.join("gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// An executable `path` holding `text`.
fn exe(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// `path` (or this process's PATH) behind `<home>/fakebin`, whose `gh` fails unless a test put another there, and
/// whose `colima` always fails: no test starts a VM under its throwaway HOME.
fn fake_path(home: &Path, path: Option<&str>) -> String {
    if !home.join("fakebin/gh").exists() {
        fake_gh(home, "exit 1\n");
    }
    if !home.join("fakebin/colima").exists() {
        exe(&home.join("fakebin/colima"), "#!/bin/sh\necho 'colima: not in tests' >&2\nexit 1\n");
    }
    format!("{}:{}", home.join("fakebin").display(), path.map_or_else(|| std::env::var("PATH").unwrap_or_default(), str::to_string))
}

/// `lkc ci <args>` in `dir` with HOME at `home`, plus `env`.
fn lkc_ci_output(dir: &Path, home: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lkc"));
    let path = fake_path(home, env.iter().find(|(k, _)| *k == "PATH").map(|(_, v)| *v));
    c.arg("ci").args(args).current_dir(dir).env("HOME", home).envs(env.iter().copied()).env("PATH", path);
    if let (Some(h), None) = (std::env::var_os("HOME"), std::env::var_os("DOCKER_CONFIG")) {
        c.env("DOCKER_CONFIG", Path::new(&h).join(".docker")); // the docker CLI's context lives in the real HOME
    }
    c.output().unwrap()
}

/// `lkc ci <args>`: (exit code, stdout).
fn lkc_ci(dir: &Path, home: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String) {
    let o = lkc_ci_output(dir, home, args, env);
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned())
}

fn ci_json(dir: &Path, home: &Path, env: &[(&str, &str)]) -> (i32, Value) {
    let (code, out) = lkc_ci(dir, home, &["--json"], env);
    (code, serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}")))
}

fn done(dir: &Path, home: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(home);
}

const NO_DOCKER: (&str, &str) = ("DOCKER_HOST", "unix:///nonexistent.sock");

#[test]
fn secrets_file_must_be_0600() {
    let (dir, home) = wf_repo("mode", "on: pull_request\njobs:\n  t:\n    runs-on: macos-latest\n    steps:\n      - run: true\n");
    let path = secrets_file(&home, "mode", "TOK=x\n", 0o644);
    let (code, v) = ci_json(&dir, &home, &[]);
    let want = format!("secrets file must be mode 0600: {}", path.display());
    assert_eq!((code, &v["error"], &v["legs"]), (2, &json!(want), &json!([])), "{v}");
    done(&dir, &home);
}

#[test]
fn missing_secret_is_empty_with_a_warning() {
    if !docker_up() {
        return;
    }
    let (dir, home) = wf_repo("nope", "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: test -z \"${{ secrets.NOPE }}\"\n");
    let (code, v) = ci_json(&dir, &home, &[]);
    let s = &v["legs"][0]["steps"][0];
    assert_eq!((code, &v["legs"][0]["where"], &s["status"]), (0, &json!("docker"), &json!("passed")), "{v}");
    assert_eq!(s["warnings"], json!(["secret NOPE was empty"]));
    done(&dir, &home);
}

/// `vars.*` come from `~/.config/lkc/ci-vars/<owner>/<name>.env`, which needs no 0600 and is not masked. A missing var
/// is empty with a warning, and a step an empty var turns off is a no-op, so the run is still verified.
#[test]
fn vars_come_from_the_vars_file() {
    use std::os::unix::fs::PermissionsExt;
    if !docker_up() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      FROM_VAR: ${{ vars.GREETING }}\n    steps:\n      - name: lighthouse\n        if: vars.LH_GATE\n        run: exit 1\n      - name: greet ${{ vars.GREETING }}\n        run: test \"$FROM_VAR\" = hello && test \"${{ vars.GREETING }}\" = hello && test -z \"${{ vars.NOPE }}\"\n";
    let (dir, home) = wf_repo("vars", wf);
    let path = home.join(".config/lkc/ci-vars/acme/vars.env");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# a comment\n\nGREETING=hello\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (code, v) = ci_json(&dir, &home, &[]);
    let s = &v["legs"][0]["steps"];
    assert_eq!((code, &s[0]["status"], &s[0]["warnings"]), (0, &json!("passed"), &json!(["var LH_GATE was empty"])), "{v}");
    assert_eq!((&s[1]["name"], &s[1]["status"], &s[1]["warnings"]), (&json!("greet hello"), &json!("passed"), &json!(["var NOPE was empty"])), "{v}");
    done(&dir, &home);
}

#[test]
fn docker_down_is_not_verified() {
    let (dir, home, path) = engine_repo("down", false);
    let (code, out, _) = engine_ci(&dir, &home, &path, &[NO_DOCKER]);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((code, &v["legs"]), (2, &json!([])), "{v}");
    assert!(v["error"].as_str().is_some_and(|e| e.starts_with("docker is not running")), "{v}");
    done(&dir, &home);
}

#[test]
fn nothing_to_run_is_not_verified() {
    let (dir, home) = wf_repo("push", "on: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n");
    let (code, v) = ci_json(&dir, &home, &[]);
    assert_eq!((code, &v["error"], &v["legs"]), (2, &json!("no workflow runs on pull_request"), &json!([])), "{v}");
    done(&dir, &home);
}

#[test]
fn native_leg_runs_on_macos() {
    if !cfg!(target_os = "macos") {
        println!("skipped: native legs run on a macOS host only");
        return;
    }
    let wf = "on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - run: test \"$RUNNER_OS\" = macOS\n      - run: echo FOO=bar >> \"$GITHUB_ENV\"\n      - run: test \"$FOO\" = bar && test -f .github/workflows/ci.yml && test ! -e .env && pwd\n";
    let (dir, home) = wf_repo("native", wf);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]); // Docker down: a native-only repo still runs
    let leg = &v["legs"][0];
    let statuses: Vec<&Value> = leg["steps"].as_array().unwrap().iter().map(|s| &s["status"]).collect();
    assert_eq!((code, &leg["where"], statuses), (0, &json!("native"), vec![&json!("passed"); 3]), "{v}");
    let log = std::fs::read_to_string(dir.join(leg["steps"][2]["log"].as_str().unwrap())).unwrap();
    let ws = log.lines().last().unwrap();
    assert!(ws.contains("lkc-ci-") && !Path::new(ws).exists(), "the workspace {ws} is removed");
    done(&dir, &home);
}

#[test]
fn native_leg_with_services_is_not_run() {
    let wf = "on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    services:\n      db:\n        image: postgres:16\n    steps:\n      - run: true\n";
    let (dir, home) = wf_repo("services", wf);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let leg = &v["legs"][0];
    assert_eq!((code, &leg["where"], &leg["reason"], &leg["steps"][0]["status"]), (2, &json!("not-run"), &json!("services need Linux"), &json!("not-run")), "{v}");
    done(&dir, &home);
}

#[test]
fn needs_order_is_respected() {
    if !docker_up() {
        return;
    }
    let job = |name: &str, extra: &str, run: &str| format!("  {name}:\n{extra}    runs-on: ubuntu-latest\n    steps:\n      - run: {run}\n");
    let wf = ["on: pull_request\njobs:\n".to_string(), job("b", "    needs: a\n", "echo b"), job("a", "", "exit 1"), job("c", "    needs: [pushonly]\n", "echo c"), job("pushonly", "    if: github.event_name == 'push'\n", "echo p")].concat();
    let (dir, home) = wf_repo("needs", &wf);
    let (code, v) = ci_json(&dir, &home, &[]);
    let legs = v["legs"].as_array().unwrap();
    let jobs: Vec<&Value> = legs.iter().map(|l| &l["job"]).collect();
    // c needs a job GitHub skips (its `if:` is false), so GitHub skips c too
    assert_eq!((code, jobs), (1, vec![&json!("a"), &json!("b")]), "{v}");
    assert_eq!((&legs[0]["steps"][0]["status"], &legs[0]["steps"][0]["exitCode"]), (&json!("failed"), &json!(1)));
    assert_eq!((&legs[1]["where"], &legs[1]["reason"], &legs[1]["steps"][0]["status"]), (&json!("not-run"), &json!("needs: a failed"), &json!("not-run")));
    done(&dir, &home);
}

/// The final review's M4 repro end to end. A local push is a same-repo PR, so `preview` runs, `e2e` (which needs it)
/// runs and fails, and the run fails, as on GitHub. With `preview` gated on what this host lacks (the PR's title), or
/// on a secret, which GitHub rejects in an `if:`, neither runs and the run is not verified: never a pass with `e2e`
/// dropped.
#[test]
fn a_job_github_may_run_is_never_dropped() {
    if !docker_up() {
        return;
    }
    let wf = |cond: &str| format!("on: pull_request\njobs:\n  preview:\n    if: {cond}\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo preview\n  e2e:\n    needs: preview\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n  unit:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n");
    let legs = |v: &Value| v["legs"].as_array().unwrap().iter().map(|l| (l["job"].clone(), l["where"].clone(), l["reason"].clone(), l["steps"][0]["status"].clone())).collect::<Vec<_>>();
    let row = |job: &str, at: &str, reason: Value, status: &str| (json!(job), json!(at), reason, json!(status));
    let (dir, home) = wf_repo("samerepo", &wf("github.event.pull_request.head.repo.full_name == github.repository"));
    let (code, v) = ci_json(&dir, &home, &[]);
    assert_eq!((code, legs(&v)), (1, vec![row("preview", "docker", Value::Null, "passed"), row("e2e", "docker", Value::Null, "failed"), row("unit", "docker", Value::Null, "passed")]), "{v}");
    done(&dir, &home);
    // a job GitHub rejects keeps no steps
    for (name, cond, why, step) in [("title", "contains(github.event.pull_request.title, '[preview]')", "if: unknown locally (github.event.pull_request.title is null here)", json!("not-run")), ("secretif", "secrets.DEPLOY_TOKEN != ''", "invalid on GitHub: secrets is not allowed in jobs.<job_id>.if", Value::Null)] {
        let (dir, home) = wf_repo(name, &wf(cond));
        let (code, v) = ci_json(&dir, &home, &[]);
        assert_eq!((code, legs(&v)), (2, vec![(json!("preview"), json!("not-run"), json!(why), step), row("e2e", "not-run", json!("needs: preview did not run locally"), "not-run"), row("unit", "docker", Value::Null, "passed")]), "{v}");
        done(&dir, &home);
    }
}

/// GitHub's documented pattern, `env: HAS_TOKEN: ${{ secrets.TOKEN != '' }}` then `if: env.HAS_TOKEN == 'true'`, with
/// the secret missing here: the step is skipped, unknown, so the run is not verified (2), never a pass with `exit 1`
/// behind it. With `TOKEN=` (empty on GitHub too) it is off for sure (0); with a value it runs and fails (1).
#[test]
fn a_secret_routed_through_env_into_an_if_is_never_a_silent_pass() {
    if !docker_up() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      HAS_TOKEN: ${{ secrets.TOKEN != '' }}\n    steps:\n      - run: echo build\n      - name: deploy\n        if: env.HAS_TOKEN == 'true'\n        run: exit 1\n";
    let (dir, home) = wf_repo("envsecret", wf);
    let deploy = |v: &Value| (v["legs"][0]["steps"][1]["status"].clone(), v["legs"][0]["steps"][1]["reason"].clone());
    let (code, v) = ci_json(&dir, &home, &[]);
    assert_eq!((code, deploy(&v)), (2, (json!("skipped"), json!("if: unknown locally (secret TOKEN missing)"))), "{v}");
    secrets_file(&home, "envsecret", "TOKEN=\n", 0o600);
    let (code, v) = ci_json(&dir, &home, &[]);
    assert_eq!((code, deploy(&v).0), (0, json!("passed")), "{v}");
    secrets_file(&home, "envsecret", "TOKEN=t\n", 0o600);
    let (code, v) = ci_json(&dir, &home, &[]);
    assert_eq!((code, deploy(&v).0), (1, json!("failed")), "{v}");
    done(&dir, &home);
}

/// A job dropped because its `if:` read an empty var has no leg to carry that var's warning: in human mode, stderr
/// says so, one note per such job. JSON is unchanged. Nothing runs here: the other leg is GitHub's.
#[test]
fn a_job_an_empty_var_turns_off_is_noted_on_stderr() {
    let wf = "on: pull_request\njobs:\n  off:\n    if: vars.DEPLOY == 'on' && vars.REGION != ''\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n  on:\n    if: vars.SKIP != 'true'\n    runs-on: windows-latest\n    steps:\n      - run: exit 0\n";
    let (dir, home) = wf_repo("dropvars", wf);
    let o = lkc_ci_output(&dir, &home, &[], &[]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(err, "lkc ci: .github/workflows/ci.yml: job off is skipped, its if: false; var DEPLOY was empty\n", "one note, for the dropped job only");
    let o = lkc_ci_output(&dir, &home, &["--json"], &[]);
    assert_eq!(String::from_utf8_lossy(&o.stderr), "", "json mode prints no note");
    done(&dir, &home);
}

/// The env pattern on the step itself: its own `env:` is in the `env` context its `if:` reads, so with the secret set the
/// step runs and fails, as on GitHub.
#[test]
fn a_steps_own_env_gates_it_end_to_end() {
    if !docker_up() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - name: deploy\n        env:\n          HAS_TOKEN: ${{ secrets.TOKEN != '' }}\n        if: env.HAS_TOKEN == 'true'\n        run: exit 1\n";
    let (dir, home) = wf_repo("stepenvif", wf);
    secrets_file(&home, "stepenvif", "TOKEN=t\n", 0o600);
    let (code, v) = ci_json(&dir, &home, &[]);
    assert_eq!((code, &v["legs"][0]["steps"][0]["status"]), (1, &json!("failed")), "{v}");
    done(&dir, &home);
}

/// "Detect changes, then gate": a step sets `$GITHUB_ENV` and `$GITHUB_OUTPUT`, and the steps after it read them in
/// their `if:` and text. They run as on GitHub, so the gated `exit 1` fails the run; an `env` key nothing set is null.
#[test]
fn github_env_and_outputs_gate_the_steps_after_them() {
    if !docker_up() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - id: changes\n        run: |\n          echo FLAG=true >> \"$GITHUB_ENV\"\n          echo web=true >> \"$GITHUB_OUTPUT\"\n      - name: env gate\n        if: env.FLAG == 'true'\n        run: test \"${{ env.FLAG }}\" = true\n      - name: never\n        if: env.NOPE == 'x'\n        run: exit 2\n      - name: output gate\n        if: steps.changes.outputs.web == 'true'\n        run: exit 1\n";
    let (dir, home) = wf_repo("gate", wf);
    let (code, v) = ci_json(&dir, &home, &[]);
    let s = |i: usize| (v["legs"][0]["steps"][i]["status"].clone(), v["legs"][0]["steps"][i]["log"].is_string());
    assert_eq!((code, s(1), s(2), s(3)), (1, (json!("passed"), true), (json!("passed"), false), (json!("failed"), true)), "{v}");
    done(&dir, &home);
}

/// The visibility matrix of LookADev's repos: every OS for a public repo (or a tag), ubuntu only for a private one.
/// Here every leg it plans is GitHub's, so nothing runs.
const VISIBILITY_MATRIX: &str = "on: pull_request\njobs:\n  t:\n    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: ${{ fromJSON((!github.event.repository.private || startsWith(github.ref, 'refs/tags/')) && '[\"windows-latest\",\"windows-2022\"]' || '[\"windows-latest\"]') }}\n    steps:\n      - run: echo hi\n";

fn legs_os(v: &Value) -> Vec<(Value, Value, Value)> {
    v["legs"].as_array().unwrap().iter().map(|l| (l["matrix"]["os"].clone(), l["where"].clone(), l["reason"].clone())).collect()
}

/// `github.event.repository.private` and `.visibility` come from `gh api repos/<owner>/<name>`, cached in
/// `~/.config/lkc/ci-repo/<owner>/<name>.json` (its dirs 0700) for later and offline runs, which don't ask gh again.
/// With neither, it is unknown, and a matrix that reads it is not planned rather than guessed.
#[test]
fn the_repo_visibility_comes_from_gh_then_from_its_cache() {
    let (dir, home) = wf_repo("visibility", VISIBILITY_MATRIX);
    let cache = home.join(".config/lkc/ci-repo/acme/visibility.json");
    let log = || std::fs::read_to_string(home.join("gh.log")).unwrap_or_default();
    let (_, v) = ci_json(&dir, &home, &[]);
    assert_eq!(legs_os(&v), [(Value::Null, json!("not-run"), json!("matrix unknown locally: github.event.repository.private"))], "gh fails, nothing cached: {v}");
    assert!(!cache.exists());
    fake_gh(&home, "echo '{\"private\":true,\"visibility\":\"private\"}'\n");
    let (_, v) = ci_json(&dir, &home, &[]);
    assert_eq!(legs_os(&v), [(json!("windows-latest"), json!("github-only"), Value::Null)], "a private repo: {v}");
    assert!(log().lines().last().is_some_and(|l| l.starts_with("api repos/acme/visibility ")), "{}", log());
    assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(&cache).unwrap()).unwrap(), json!({"private": true, "visibility": "private"}));
    use std::os::unix::fs::PermissionsExt;
    for d in [cache.parent().unwrap(), cache.parent().unwrap().parent().unwrap()] {
        assert_eq!(std::fs::metadata(d).unwrap().permissions().mode() & 0o777, 0o700, "{}", d.display());
    }
    fake_gh(&home, "exit 1\n");
    let calls = log().lines().count();
    let (_, v) = ci_json(&dir, &home, &[]);
    assert_eq!((legs_os(&v).len(), log().lines().count()), (1, calls + 1), "offline: gh is asked, then the cache answers");
    std::fs::write(&cache, "{\"private\":false,\"visibility\":\"public\"}").unwrap();
    let (_, v) = ci_json(&dir, &home, &[]);
    assert_eq!(legs_os(&v).iter().map(|l| l.0.clone()).collect::<Vec<_>>(), [json!("windows-latest"), json!("windows-2022")], "a public repo: {v}");
    fake_gh(&home, "echo '{\"private\":true,\"visibility\":\"private\"}'\n");
    let (_, v) = ci_json(&dir, &home, &[]);
    assert_eq!(legs_os(&v).len(), 1, "gh's answer beats a stale cache: {v}");
    assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(&cache).unwrap()).unwrap()["private"], json!(true), "and replaces it");
    done(&dir, &home);
}

/// A FIFO at the cache path is neither read nor written: either would hang the pre-push hook. With gh failing, only the
/// cache could answer, and a FIFO is none; with gh answering, its answer stands and nothing is cached.
#[test]
fn the_repo_visibility_cache_is_never_a_fifo() {
    let (dir, home) = wf_repo("visfifo", VISIBILITY_MATRIX);
    let cache = home.join(".config/lkc/ci-repo/acme/visfifo.json");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    assert!(Command::new("mkfifo").arg(&cache).status().unwrap().success());
    let within = |secs: u64| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lkc")).args(["ci", "--json"]).current_dir(&dir).env("HOME", &home).env("PATH", fake_path(&home, None)).stdout(Stdio::piped()).spawn().unwrap();
        let t = std::time::Instant::now();
        while c.try_wait().unwrap().is_none() {
            if t.elapsed().as_secs() > secs {
                let _ = c.kill();
                let _ = c.wait();
                panic!("lkc ci hung on the FIFO");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        serde_json::from_str::<Value>(&String::from_utf8_lossy(&c.wait_with_output().unwrap().stdout)).unwrap()
    };
    assert_eq!(legs_os(&within(20))[0].1, json!("not-run"));
    fake_gh(&home, "echo '{\"private\":true,\"visibility\":\"private\"}'\n");
    assert_eq!(legs_os(&within(20)), [(json!("windows-latest"), json!("github-only"), Value::Null)]);
    done(&dir, &home);
}

/// The cache is never read or written through a symlink.
#[test]
fn the_repo_visibility_cache_is_not_followed_through_a_symlink() {
    let (dir, home) = wf_repo("vislink", VISIBILITY_MATRIX);
    let cache = home.join(".config/lkc/ci-repo/acme/vislink.json");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let outside = home.join("outside.json");
    std::fs::write(&outside, "{\"private\":false,\"visibility\":\"public\"}").unwrap();
    std::os::unix::fs::symlink(&outside, &cache).unwrap();
    let (_, v) = ci_json(&dir, &home, &[]);
    assert_eq!(legs_os(&v)[0].1, json!("not-run"), "the link is not read: {v}");
    fake_gh(&home, "echo '{\"private\":true,\"visibility\":\"private\"}'\n");
    let (_, v) = ci_json(&dir, &home, &[]);
    assert_eq!(legs_os(&v), [(json!("windows-latest"), json!("github-only"), Value::Null)], "{v}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "{\"private\":false,\"visibility\":\"public\"}", "not written through the link");
    assert!(std::fs::symlink_metadata(&cache).unwrap().file_type().is_symlink());
    done(&dir, &home);
}

/// gh is asked for the repository's visibility only when a workflow reads it (`github.event.repository.private` or
/// `.visibility`, or `github.repository_visibility`): a push never waits on a hung gh for nothing. Nothing runs here.
#[test]
fn gh_is_asked_only_when_a_workflow_reads_the_visibility() {
    let (dir, home) = wf_repo("lazygh", "on: pull_request\njobs:\n  t:\n    runs-on: windows-latest\n    steps:\n      - run: echo hi\n");
    fake_gh(&home, "sleep 30\n");
    let t = std::time::Instant::now();
    let (_, v) = ci_json(&dir, &home, &[]);
    assert!(t.elapsed() < std::time::Duration::from_secs(5) && !home.join("gh.log").exists(), "gh asked, {:?}: {v}", t.elapsed());
    commit_files(&dir, &[(".github/workflows/ci.yml", "on: pull_request\njobs:\n  t:\n    if: github.repository_visibility == 'private'\n    runs-on: windows-latest\n    steps:\n      - run: echo hi\n")]);
    fake_gh(&home, "echo '{\"private\":true,\"visibility\":\"private\"}'\n");
    let (_, v) = ci_json(&dir, &home, &[]);
    assert_eq!((legs_os(&v).len(), &v["legs"][0]["where"]), (1, &json!("github-only")), "{v}");
    assert!(std::fs::read_to_string(home.join("gh.log")).unwrap().starts_with("api repos/acme/lazygh "));
    done(&dir, &home);
}

/// The PR's author is gh's login on this host (`hosts.yml`'s `user:`), so a bot gate is decided; without one it is
/// unknown. Nothing runs here: the bot job is dropped or not run, the other leg is GitHub's.
#[test]
fn the_pr_author_is_the_gh_login() {
    let wf = "on: pull_request\njobs:\n  bot:\n    if: github.event.pull_request.user.login == 'dependabot[bot]'\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n  win:\n    runs-on: windows-latest\n    steps:\n      - run: exit 0\n";
    let (dir, home) = wf_repo("ghlogin", wf);
    let gh = home.join("gh");
    std::fs::create_dir_all(&gh).unwrap();
    let env = [("GH_CONFIG_DIR", gh.to_str().unwrap())];
    let jobs = |v: &Value| v["legs"].as_array().unwrap().iter().map(|l| (l["job"].clone(), l["where"].clone(), l["reason"].clone())).collect::<Vec<_>>();
    let win = (json!("win"), json!("github-only"), Value::Null);
    let (code, v) = ci_json(&dir, &home, &env);
    assert_eq!((code, jobs(&v)), (2, vec![(json!("bot"), json!("not-run"), json!("if: unknown locally (github.event.pull_request.user.login is null here)")), win.clone()]), "{v}");
    std::fs::write(gh.join("hosts.yml"), "github.com:\n    git_protocol: ssh\n    user: octocat\n").unwrap();
    let (code, v) = ci_json(&dir, &home, &env);
    assert_eq!((code, jobs(&v)), (2, vec![win]), "{v}");
    done(&dir, &home);
}

/// The `--json` shape LookATester's `ci` check reads, pinned; and the human output, one line per leg and per failed
/// step, with secrets masked in both.
#[test]
fn json_report_shape_is_pinned() {
    let wf = "on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - name: greet ${{ secrets.TOK }}\n        run: echo \"hi ${{ secrets.TOK }}\" && exit 4\n";
    let (dir, home) = wf_repo("shape", wf);
    secrets_file(&home, "shape", "# a comment\n\nTOK=s3cr3t-v4lue\n", 0o600);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&v), ["durationMs", "error", "legs", "rev"], "{v}");
    assert_eq!(keys(&v["legs"][0]), ["image", "job", "jobLine", "matrix", "reason", "steps", "where", "workflow"]);
    assert_eq!(keys(&v["legs"][0]["steps"][0]), ["continueOnError", "durationMs", "exitCode", "line", "log", "name", "reason", "status", "warnings"]);
    let sha = String::from_utf8(Command::new("git").arg("-C").arg(&dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap();
    assert_eq!((&v["rev"], &v["error"], v["durationMs"].is_u64()), (&json!(sha.trim()), &Value::Null, true));
    let (leg, step) = (&v["legs"][0], &v["legs"][0]["steps"][0]);
    assert_eq!((&leg["workflow"], &leg["job"], &leg["jobLine"], &leg["matrix"]), (&json!(".github/workflows/ci.yml"), &json!("mac"), &json!(3), &json!({})));
    assert_eq!((&step["name"], &step["line"], &step["continueOnError"]), (&json!("greet ***"), &json!(6), &json!(false)));
    let (hcode, human) = lkc_ci(&dir, &home, &[], &[NO_DOCKER]);
    assert!(!v.to_string().contains("s3cr3t") && !human.contains("s3cr3t"), "{v}\n{human}");
    if !cfg!(target_os = "macos") {
        assert_eq!((code, hcode, &leg["where"]), (2, 2, &json!("not-run")), "{v}");
        return done(&dir, &home);
    }
    assert_eq!((code, hcode, &leg["where"], &step["status"], &step["exitCode"]), (1, 1, &json!("native"), &json!("failed"), &json!(4)), "{v}");
    let log = std::fs::read_to_string(dir.join(step["log"].as_str().unwrap())).unwrap();
    assert_eq!(log, "hi ***\n");
    let lines: Vec<&str> = human.lines().collect();
    assert_eq!(lines.len(), 2, "one leg, one failed step: {human}");
    assert!(lines[0].starts_with("native") && lines[0].contains("mac") && lines[0].contains("failed"), "{human}");
    assert!(lines[1].contains("greet ***") && lines[1].contains("exit 4") && lines[1].contains(":6"), "{human}");
    done(&dir, &home);
}

/// Commits `files` (path, content) on top of `dir`'s HEAD.
fn commit_files(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        std::fs::write(dir.join(path), text).unwrap();
        git(dir, &["add", path]);
    }
    git(dir, &["commit", "-q", "-m", "files"]);
}

fn native_only() -> bool {
    let mac = cfg!(target_os = "macos");
    if !mac {
        println!("skipped: native legs run on a macOS host only");
    }
    mac
}

#[test]
fn github_workspace_on_a_native_leg_is_its_temp_dir() {
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  ws:\n    runs-on: macos-latest\n    steps:\n      - run: test -f marker\n        working-directory: ${{ github.workspace }}/sub\n      - run: echo \"${{ github.workspace }}\"\n";
    let (dir, home) = wf_repo("ws", wf);
    commit_files(&dir, &[("sub/marker", "")]);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    assert_eq!((code, &v["legs"][0]["steps"][0]["status"]), (0, &json!("passed")), "{v}");
    let log = std::fs::read_to_string(dir.join(v["legs"][0]["steps"][1]["log"].as_str().unwrap())).unwrap();
    assert!(log.contains("/lkc-ci-") && log.trim_end().ends_with("/work"), "the leg's temp workspace: {log}");
    done(&dir, &home);
}

/// The workspace is what `actions/checkout` leaves, not `git archive`'s output: `export-ignore` keeps nothing out.
#[test]
fn export_ignore_does_not_thin_the_workspace() {
    let Some(wf) = local_jobs("          test -f tests/t.txt\n          test \"$(cat subst.txt)\" = '$Format:%H$'\n", "") else { return };
    let (dir, home) = wf_repo("exportignore", &wf);
    commit_files(&dir, &[(".gitattributes", "tests export-ignore\nsubst.txt export-subst\n"), ("tests/t.txt", "t\n"), ("subst.txt", "$Format:%H$")]);
    all_pass(&dir, &home, "HEAD", &[]);
    done(&dir, &home);
}

/// What `actions/checkout` leaves with `fetch-depth: 1`, checked by a step: the index matches the files, even to
/// plumbing that doesn't refresh it (first: `git status` would refresh it), shallow, HEAD at the commit, `git log --
/// <path>` works, origin the GitHub URL.
const GIT_WS: &str = "          set -x\n          git diff-index --quiet HEAD\n          test \"$(git rev-parse HEAD)\" = \"$GITHUB_SHA\"\n          test \"$(git rev-parse --is-shallow-repository)\" = true\n          git log -1 --format=%cI -- 'dir/b.txt' | grep -q T\n          test \"$(git remote get-url origin)\" = \"https://github.com/${{ github.repository }}\"\n          test -z \"$(git status --porcelain)\"\n";

/// A runner's filesystem is case-sensitive: none of the macOS host's `git init` settings.
const GIT_WS_LINUX: &str = "          test \"$(git config --get core.ignorecase)\" != true\n          test \"$(git config --get core.precomposeunicode)\" != true\n";

/// A workflow with one job per leg this host can run, each a `run: |` step of `check`: `linux` (Docker, plus `linux`)
/// when Docker is up, `mac` (native) on a macOS host. `None`, said, when it can run neither: a native leg needs no Docker.
fn local_jobs(check: &str, linux: &str) -> Option<String> {
    let job = |name: &str, os: &str, extra: &str| format!("  {name}:\n    runs-on: {os}\n    steps:\n      - name: check\n        run: |\n{check}{extra}");
    let mut jobs = vec![];
    if docker_up() {
        jobs.push(job("linux", "ubuntu-latest", linux));
    }
    if cfg!(target_os = "macos") {
        jobs.push(job("mac", "macos-latest", ""));
    }
    if jobs.is_empty() {
        println!("skipped: neither Docker nor a macOS host");
        return None;
    }
    Some(format!("on: pull_request\njobs:\n{}", jobs.concat()))
}

/// `lkc ci --json --rev <rev>` with `env`, asserting it ran every leg and each passed.
fn all_pass(dir: &Path, home: &Path, rev: &str, env: &[(&str, &str)]) {
    let (code, out) = lkc_ci(dir, home, &["--json", "--rev", rev], env);
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    let legs = v["legs"].as_array().unwrap();
    let ok = legs.iter().all(|l| matches!(l["where"].as_str(), Some("docker" | "native")) && l["steps"][0]["status"] == "passed");
    assert!(code == 0 && !legs.is_empty() && ok, "{v}");
}

/// On both kinds of leg the workspace is a git repo, as `actions/checkout` leaves it, here at a commit that is no
/// branch's tip.
#[test]
fn the_workspace_is_a_shallow_clone_on_every_leg() {
    let Some(wf) = local_jobs(GIT_WS, GIT_WS_LINUX) else { return };
    let (dir, home) = wf_repo("gitws", &wf);
    commit_files(&dir, &[("dir/b.txt", "b\n")]);
    commit_files(&dir, &[("c.txt", "c\n")]);
    all_pass(&dir, &home, "HEAD~1", &[]);
    done(&dir, &home);
}

/// A run leaves the checkout's `git status` clean: `.looka/ci` logs ignore themselves, as verify's evidence does.
#[test]
fn a_run_leaves_git_status_clean() {
    let Some(wf) = local_jobs("          echo hi\n", "") else { return };
    let (dir, home) = wf_repo("status", &wf);
    std::fs::remove_file(dir.join(".env")).unwrap();
    all_pass(&dir, &home, "HEAD", &[]);
    let status = Command::new("git").arg("-C").arg(&dir).args(["status", "--porcelain", "--untracked-files=all"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&status.stdout), "", "lkc ci left files for git to see");
    assert!(dir.join(".looka/ci").is_dir());
    done(&dir, &home);
}

/// A runner's env beyond the basics: `$GITHUB_STEP_SUMMARY` and `$GITHUB_STATE` files a step can append to (unquoted,
/// as workflows do), a `$RUNNER_TEMP` dir of its own, and the PR's repository and refs.
#[test]
fn steps_get_the_runner_files_temp_dir_and_refs() {
    let check = "          echo '## done' >> $GITHUB_STEP_SUMMARY\n          echo k=v >> $GITHUB_STATE\n          test -d \"$RUNNER_TEMP\" && echo x > $RUNNER_TEMP/x && test -f \"$RUNNER_TEMP/x\"\n          test \"$GITHUB_REPOSITORY\" = acme/runnerenv\n          test -n \"$GITHUB_HEAD_REF\" && test \"$GITHUB_HEAD_REF\" = \"${{ github.head_ref }}\"\n          test \"$GITHUB_BASE_REF\" = develop && test \"${{ github.base_ref }}\" = develop\n";
    let Some(wf) = local_jobs(check, "") else { return };
    let (dir, home) = wf_repo("runnerenv", &wf);
    git(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop"]); // the base: never assumed
    all_pass(&dir, &home, "HEAD", &[]);
    done(&dir, &home);
}

/// A step's own `env:` comes last in its process env, after what `$GITHUB_ENV` carried, as on GitHub; a step without
/// one still gets the carried value. On every kind of leg this host runs.
#[test]
fn a_steps_own_env_beats_github_env() {
    let steps = "    steps:\n      - run: echo FOO=y >> \"$GITHUB_ENV\"\n      - env:\n          FOO: x\n        run: test \"$FOO\" = x\n      - run: test \"$FOO\" = y\n";
    let mut jobs = vec![];
    if docker_up() {
        jobs.push(format!("  linux:\n    runs-on: ubuntu-latest\n{steps}"));
    }
    if cfg!(target_os = "macos") {
        jobs.push(format!("  mac:\n    runs-on: macos-latest\n{steps}"));
    }
    if jobs.is_empty() {
        return println!("skipped: neither Docker nor a macOS host");
    }
    let (dir, home) = wf_repo("ownenv", &format!("on: pull_request\njobs:\n{}", jobs.concat()));
    let (code, v) = ci_json(&dir, &home, &[]);
    let statuses: Vec<Vec<Value>> = v["legs"].as_array().unwrap().iter().map(|l| l["steps"].as_array().unwrap().iter().map(|s| s["status"].clone()).collect()).collect();
    assert_eq!((code, statuses), (0, vec![vec![json!("passed"); 3]; jobs.len()]), "{v}");
    done(&dir, &home);
}

/// On a Mac the workspace is streamed with the system's bsdtar, whose flags lkc passes: a GNU tar first on PATH
/// (Homebrew's gnu-tar with its gnubin dir) would refuse them and leave every Docker leg not run.
#[test]
fn another_tar_first_on_path_does_not_break_docker_legs() {
    use std::os::unix::fs::PermissionsExt;
    if !cfg!(target_os = "macos") || !docker_up() {
        println!("skipped: needs a macOS host and Docker");
        return;
    }
    let (dir, home) = wf_repo("gnutar", "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: test -f .github/workflows/ci.yml\n");
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("tar"), "#!/bin/sh\necho not this tar >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(bin.join("tar"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    all_pass(&dir, &home, "HEAD", &[("PATH", &path)]);
    done(&dir, &home);
}

/// What a run must leave as it was in the source repo: HEAD, refs, objects, local config, the shallow file, the index.
fn repo_state(dir: &Path) -> (String, Vec<u8>) {
    let out = |args: &[&str]| String::from_utf8_lossy(&Command::new("git").arg("-C").arg(dir).args(args).output().unwrap().stdout).into_owned();
    let git = [out(&["symbolic-ref", "-q", "HEAD"]), out(&["rev-parse", "HEAD"]), out(&["for-each-ref"]), out(&["count-objects", "-v"]), out(&["config", "--local", "--list"])].concat();
    (format!("{git}shallow={}", dir.join(".git/shallow").exists()), std::fs::read(dir.join(".git/index")).unwrap())
}

/// From a git hook, `lkc ci` inherits the hook's `GIT_DIR` and `GIT_INDEX_FILE`, absolute and naming the source repo.
/// The workspace still gets a `.git` of its own, and the source repo is left as it was.
#[test]
fn a_git_hook_env_does_not_reach_the_source_repo() {
    let Some(wf) = local_jobs(GIT_WS, GIT_WS_LINUX) else { return };
    let (dir, home) = wf_repo("hookenv", &wf);
    commit_files(&dir, &[("dir/b.txt", "b\n")]);
    commit_files(&dir, &[("c.txt", "c\n")]);
    let before = repo_state(&dir);
    let (git_dir, index) = (dir.join(".git").display().to_string(), dir.join(".git/index").display().to_string());
    all_pass(&dir, &home, "HEAD~1", &[("GIT_DIR", &git_dir), ("GIT_INDEX_FILE", &index)]);
    let after = repo_state(&dir);
    assert_eq!(after.0, before.0, "the source repo's HEAD, refs, objects, config or shallow file changed");
    assert!(after.1 == before.1, "the source repo's index changed");
    done(&dir, &home);
}

/// On a native leg a setup action can't install anything: the host's toolchain must be the one it pins.
#[test]
fn setup_actions_check_the_host_toolchain_on_native_legs() {
    if !native_only() {
        return;
    }
    let node = Command::new("node").arg("--version").output().ok().filter(|o| o.status.success());
    let Some(major) = node.map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_start_matches('v').split('.').next().unwrap_or("").to_string()) else {
        println!("skipped: no node on this host");
        return;
    };
    let wf = |v: &str| format!("on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - uses: actions/setup-node@v4\n        with:\n          node-version: {v}\n      - run: node --version\n");
    let (dir, home) = wf_repo("setup-old", &wf("1"));
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let s = &v["legs"][0]["steps"];
    // the steps after it would run on the wrong node: not run
    assert_eq!((code, &s[0]["status"], &s[1]["status"]), (2, &json!("skipped"), &json!("not-run")), "{v}");
    assert!(s[0]["reason"].as_str().is_some_and(|r| r.starts_with("host node ") && r.ends_with(" != 1")), "{v}");
    done(&dir, &home);
    let (dir, home) = wf_repo("setup-host", &wf(&major));
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let s = &v["legs"][0]["steps"];
    assert_eq!((code, &s[0]["status"], &s[1]["status"]), (0, &json!("passed"), &json!("passed")), "{v}");
    done(&dir, &home);
}

/// A native step runs as on a runner, which has no user git config or gh login: the user's `~/.gitconfig` (its global
/// hooks, which would run LookATester and so `lkc ci` again on a step's push, and its gh credential helper) stays out.
#[test]
fn native_steps_get_no_user_git_or_gh_config() {
    if !native_only() {
        return;
    }
    let check = "      - run: |\n          test -z \"$(git config --global --get core.hooksPath)\"\n          test -z \"$(git config --get core.hooksPath)\"\n          test -z \"$(git config --get-urlmatch credential.helper https://github.com)\"\n          test \"$GIT_TERMINAL_PROMPT\" = 0 && test \"$GIT_CONFIG_NOSYSTEM\" = 1\n          test -n \"$GH_CONFIG_DIR\" && test ! -e \"$GH_CONFIG_DIR/hosts.yml\"\n";
    let (dir, home) = wf_repo("gitcfg", &format!("on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n{check}"));
    std::fs::write(home.join(".gitconfig"), "[core]\n\thooksPath = /nonexistent/hooks\n[credential \"https://github.com\"]\n\thelper = !gh auth git-credential\n").unwrap();
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    assert_eq!((code, &v["legs"][0]["steps"][0]["status"]), (0, &json!("passed")), "{v}");
    done(&dir, &home);
}

/// A native step's global git config is the leg's own, empty to start and writable, as a runner's is: a step can set
/// `user.name` there for the steps after it, and the user's `~/.gitconfig` is left as it was.
#[test]
fn a_native_step_can_set_its_global_git_config() {
    if !native_only() {
        return;
    }
    let steps = "      - run: git config --global user.name bot && git config --global user.email bot@example.com\n      - run: test \"$(git config --global user.name)\" = bot && test \"$(git config user.email)\" = bot@example.com\n";
    let (dir, home) = wf_repo("gitset", &format!("on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n{steps}"));
    std::fs::write(home.join(".gitconfig"), "[core]\n\thooksPath = /nonexistent/hooks\n").unwrap();
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let s = &v["legs"][0]["steps"];
    assert_eq!((code, &s[0]["status"], &s[1]["status"]), (0, &json!("passed"), &json!("passed")), "{v}");
    assert_eq!(std::fs::read_to_string(home.join(".gitconfig")).unwrap(), "[core]\n\thooksPath = /nonexistent/hooks\n");
    done(&dir, &home);
}

/// A job's `continue-on-error` stops the leg at its first failure, as GitHub stops the job, and only keeps that failure
/// out of the exit code: the steps after it don't run on this host, nor on GitHub, whose run is green. Reported
/// `continueOnError`, the failure leaves the rest of the leg not run "after a failed step", which fails nothing (0).
#[test]
fn a_job_continue_on_error_stops_at_the_first_failure() {
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    continue-on-error: true\n    steps:\n      - run: exit 3\n      - run: touch \"$HOME/ran\"\n";
    let (dir, home) = wf_repo("jobcoe", wf);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let s = &v["legs"][0]["steps"];
    assert_eq!((&s[0]["status"], &s[0]["exitCode"], &s[0]["continueOnError"], &s[1]["status"], &s[1]["reason"]), (&json!("failed"), &json!(3), &json!(true), &json!("not-run"), &json!("after a failed step")), "{v}");
    assert!(!home.join("ran").exists(), "a step after the failure ran on this host");
    assert_eq!(code, 0, "{v}");
    done(&dir, &home);
}

/// `(status, reason)` of step `i` in every leg.
fn step_at(v: &Value, i: usize) -> Vec<(Value, Value)> {
    v["legs"].as_array().unwrap().iter().map(|l| (l["steps"][i]["status"].clone(), l["steps"][i]["reason"].clone())).collect()
}

/// GitHub's "is the secret there?" patterns, through `$GITHUB_OUTPUT`, `$GITHUB_ENV` and a continue-on-error step's
/// outcome: a step that ran with a missing secret hands on nothing known. Missing, each gate is skipped as unknown (2),
/// never a silent pass; set, each gate runs its `exit 1` (1); set empty, as GitHub has it then, none does (0).
#[test]
fn a_missing_secret_taints_what_its_step_hands_on() {
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  viaoutput:\n    runs-on: macos-latest\n    steps:\n      - id: check\n        run: |\n          if [ -n \"${{ secrets.DEPLOY_TOKEN }}\" ]; then echo available=true >> \"$GITHUB_OUTPUT\"; else echo available=false >> \"$GITHUB_OUTPUT\"; fi\n      - name: deploy preview\n        if: steps.check.outputs.available == 'true'\n        run: exit 1\n  viaenv:\n    runs-on: macos-latest\n    env:\n      TOKEN: ${{ secrets.DEPLOY_TOKEN }}\n    steps:\n      - run: '[ -n \"$TOKEN\" ] && echo HAS_TOKEN=true >> \"$GITHUB_ENV\" || true'\n      - name: deploy preview\n        if: env.HAS_TOKEN == 'true'\n        run: exit 1\n  viaoutcome:\n    runs-on: macos-latest\n    steps:\n      - id: login\n        continue-on-error: true\n        env:\n          TOKEN: ${{ secrets.DEPLOY_TOKEN }}\n        run: test -n \"$TOKEN\"\n      - name: publish preview\n        if: steps.login.outcome == 'success'\n        run: exit 1\n";
    let (dir, home) = wf_repo("taint", wf);
    let status = |v: &Value| step_at(v, 1).into_iter().map(|s| s.0).collect::<Vec<_>>();
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    assert_eq!((code, step_at(&v, 1)), (2, vec![(json!("skipped"), json!("if: unknown locally (secret DEPLOY_TOKEN missing)")); 3]), "{v}");
    secrets_file(&home, "taint", "DEPLOY_TOKEN=tok-123\n", 0o600);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    assert_eq!((code, status(&v)), (1, vec![json!("failed"); 3]), "{v}");
    secrets_file(&home, "taint", "DEPLOY_TOKEN=\n", 0o600);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    assert_eq!((code, status(&v)), (0, vec![json!("passed"); 3]), "{v}");
    done(&dir, &home);
}

/// `steps.<id>` as GitHub has it: a continue-on-error failure's outcome is `failure` and its conclusion `success`, and a
/// step whose `if:` is false (for sure, at plan time) is `skipped`, outputs empty. So `noopid`'s gate runs its `exit 1`.
#[test]
fn steps_of_a_failed_or_skipped_step_read_as_on_github() {
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  coe:\n    runs-on: macos-latest\n    steps:\n      - id: x\n        continue-on-error: true\n        run: exit 3\n      - name: outcome failure, conclusion success\n        if: steps.x.outcome == 'failure' && steps.x.conclusion == 'success'\n        run: echo ok-coe\n      - name: conclusion failure\n        if: steps.x.conclusion == 'failure'\n        run: exit 1\n  noopid:\n    runs-on: macos-latest\n    steps:\n      - run: echo hi\n      - id: y\n        if: github.event_name == 'push'\n        run: echo never\n      - name: reads a plan-time skipped step\n        if: steps.y.outcome == 'skipped' && steps.y.conclusion == 'skipped' && steps.y.outputs.z == ''\n        run: exit 1\n";
    let (dir, home) = wf_repo("stepsctx", wf);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let legs: Vec<Vec<Value>> = v["legs"].as_array().unwrap().iter().map(|l| l["steps"].as_array().unwrap().iter().map(|s| s["status"].clone()).collect()).collect();
    assert_eq!((code, legs), (1, vec![vec![json!("failed"), json!("passed"), json!("passed")], vec![json!("passed"), json!("passed"), json!("failed")]]), "{v}");
    assert!(std::fs::read_to_string(dir.join(v["legs"][0]["steps"][1]["log"].as_str().unwrap())).unwrap().contains("ok-coe"), "{v}");
    assert!(v["legs"][0]["steps"][2]["log"].is_null(), "conclusion failure is off: {v}");
    done(&dir, &home);
}

/// What `$GITHUB_ENV` set is what every step field after it reads, a `uses:` step's `if:` too: the deploy action runs on
/// GitHub (left out here, so 2), and so does the run step gated the same way.
#[test]
fn github_env_decides_every_step_field_after_it() {
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  usesstale:\n    runs-on: macos-latest\n    env:\n      SHOULD_DEPLOY: 'false'\n    steps:\n      - run: echo \"SHOULD_DEPLOY=true\" >> \"$GITHUB_ENV\"\n      - name: deploy action gated by an overridden job env\n        uses: acme/deploy-action@v1\n        if: env.SHOULD_DEPLOY == 'true'\n      - name: run step gated the same way\n        if: env.SHOULD_DEPLOY == 'true'\n        run: echo late-run-sees-true\n";
    let (dir, home) = wf_repo("usesstale", wf);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    assert_eq!((code, step_at(&v, 1), step_at(&v, 2)[0].0.clone()), (2, vec![(json!("skipped"), json!("unsupported-uses: acme/deploy-action@v1"))], json!("passed")), "{v}");
    assert!(std::fs::read_to_string(dir.join(v["legs"][0]["steps"][2]["log"].as_str().unwrap())).unwrap().contains("late-run-sees-true"), "{v}");
    done(&dir, &home);
}

/// A step's `continue-on-error` reads the env it really gets: `$GITHUB_ENV` turned it false, so the failure fails the run.
#[test]
fn continue_on_error_reads_github_env() {
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  coeexpr:\n    runs-on: macos-latest\n    env:\n      ALLOW_FAIL: 'true'\n    steps:\n      - run: echo \"ALLOW_FAIL=false\" >> \"$GITHUB_ENV\"\n      - name: optional only while ALLOW_FAIL is true\n        continue-on-error: ${{ env.ALLOW_FAIL == 'true' }}\n        run: exit 1\n";
    let (dir, home) = wf_repo("coeexpr", wf);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let s = &v["legs"][0]["steps"][1];
    assert_eq!((code, &s["status"], &s["continueOnError"]), (1, &json!("failed"), &json!(false)), "{v}");
    done(&dir, &home);
}

/// An action lkc stands in for may export env keys it doesn't see (`dtolnay/rust-toolchain` sets
/// `CARGO_TERM_COLOR`): after one, a key nothing lkc ran set is unknown, not null, so the gated `exit 1` is not a
/// silent pass. A step left out (skipped) may set it too, as GitHub may run it. A key the job sets stays known.
#[test]
fn an_env_key_after_a_stood_in_action_is_unknown() {
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  actionenv:\n    runs-on: macos-latest\n    env:\n      MINE: 'yes'\n    steps:\n      - uses: dtolnay/rust-toolchain@stable\n      - name: gated by an env the action exports\n        if: env.CARGO_TERM_COLOR == 'always'\n        run: exit 1\n      - run: echo a\n      - name: late, same key\n        if: env.CARGO_TERM_COLOR == 'always'\n        run: exit 1\n      - name: a key the job sets\n        if: env.MINE == 'yes'\n        run: echo mine\n";
    let (dir, home) = wf_repo("actionenv", wf);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let unknown = |from: &str| vec![(json!("skipped"), json!(format!("if: unknown locally (env.CARGO_TERM_COLOR may come from {from})")))];
    let (first, then) = (unknown("dtolnay/rust-toolchain@stable"), unknown("dtolnay/rust-toolchain@stable; env.CARGO_TERM_COLOR may come from gated by an env the action exports"));
    assert_eq!((code, step_at(&v, 1), step_at(&v, 3), step_at(&v, 4)[0].0.clone()), (2, first, then, json!("passed")), "{v}");
    done(&dir, &home);
}

/// A step's own `timeout-minutes` (whole minutes, as GitHub's runner truncates it) fails it as a timeout, though the
/// job has time left: the leg stops there, unless the step continues on error, which GitHub's runner applies to a
/// timeout too. Takes a minute.
#[test]
fn a_steps_own_timeout_fails_it() {
    if !native_only() {
        return;
    }
    let job = |name: &str, extra: &str| format!("  {name}:\n    runs-on: macos-latest\n    steps:\n      - run: sleep 90\n        timeout-minutes: 1.9\n{extra}      - run: echo after\n");
    let wf = format!("on: pull_request\njobs:\n{}{}", job("hard", ""), job("coe", "        continue-on-error: true\n"));
    let (dir, home) = wf_repo("steptimeout", &wf);
    let (code, v) = ci_json(&dir, &home, &[NO_DOCKER]);
    let legs: Vec<_> = v["legs"].as_array().unwrap().iter().map(|l| (l["reason"].clone(), l["steps"][0]["status"].clone(), l["steps"][0]["reason"].clone(), l["steps"][1]["status"].clone())).collect();
    let row = |after: &str| (Value::Null, json!("failed"), json!("timeout"), json!(after));
    assert_eq!((code, legs), (1, vec![row("not-run"), row("passed")]), "{v}");
    assert!(v["legs"][0]["steps"][0]["durationMs"].as_u64().is_some_and(|d| (59_000..80_000).contains(&d)), "{v}");
    done(&dir, &home);
}

/// GitHub's runner refuses `NODE_OPTIONS` (any case) in `$GITHUB_ENV` and says so; the other keys go through.
#[test]
fn github_env_cannot_set_node_options() {
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - run: printf 'NODE_OPTIONS=--no-such-flag\\nnode_options=x\\nOK=1\\n' >> \"$GITHUB_ENV\"\n      - run: test -z \"$NODE_OPTIONS\" && test -z \"$node_options\" && test \"$OK\" = 1\n      - if: env.NODE_OPTIONS != ''\n        run: exit 1\n";
    let (dir, home) = wf_repo("nodeopts", wf);
    let (code, v) = ci_json(&dir, &home, &[("NODE_OPTIONS", ""), NO_DOCKER]);
    let s = &v["legs"][0]["steps"];
    assert_eq!((code, &s[1]["status"], &s[2]["status"], &s[2]["log"]), (0, &json!("passed"), &json!("passed"), &Value::Null), "{v}");
    assert_eq!(s[0]["warnings"], json!(["$GITHUB_ENV can't set NODE_OPTIONS (GitHub's runner refuses it)", "$GITHUB_ENV can't set node_options (GitHub's runner refuses it)"]), "{v}");
    done(&dir, &home);
}

/// `$GITHUB_PATH` entries go in front of the PATH the step itself has, its own `env: PATH` (or the job's, or the
/// workflow's) when it sets one, else the host's, as GitHub's runner prepends them. The step env order holds too: its own
/// over `$GITHUB_ENV` over the job's. On every kind of leg this host runs.
#[test]
fn github_path_goes_in_front_of_the_steps_own_path() {
    let steps = "    env:\n      J: job\n      W: wf-or-job\n    steps:\n      - run: |\n          echo \"J=carried\" >> \"$GITHUB_ENV\"\n          echo \"S=carried\" >> \"$GITHUB_ENV\"\n          echo \"/opt/lkcrv/bin\" >> \"$GITHUB_PATH\"\n      - name: own env beats carried, carried beats job\n        env:\n          S: own\n        run: test \"$J\" = carried && test \"$S\" = own && test \"$W\" = wf-or-job && case \"$PATH\" in /opt/lkcrv/bin:*) ;; *) exit 9;; esac\n      - name: late step, same\n        env:\n          S: own2\n        if: env.S == 'own2' && env.J == 'carried'\n        run: test \"$S\" = own2 && test \"${{ env.S }}\" = own2 && test \"${{ env.J }}\" = carried && test \"$J\" = carried\n      - name: step env PATH with GITHUB_PATH\n        env:\n          PATH: /custom/bin:/usr/bin:/bin\n        run: echo \"$PATH\"; case \"$PATH\" in /opt/lkcrv/bin:/custom/bin:/usr/bin:/bin) ;; *) exit 8;; esac\n";
    let mut jobs = vec![];
    if docker_up() {
        jobs.push(format!("  linux:\n    runs-on: ubuntu-latest\n{steps}"));
    }
    if cfg!(target_os = "macos") {
        jobs.push(format!("  mac:\n    runs-on: macos-latest\n{steps}"));
    }
    if jobs.is_empty() {
        return println!("skipped: neither Docker nor a macOS host");
    }
    let (dir, home) = wf_repo("ghpath", &format!("on: pull_request\njobs:\n{}", jobs.concat()));
    let (code, v) = ci_json(&dir, &home, &[]);
    let statuses: Vec<Vec<Value>> = v["legs"].as_array().unwrap().iter().map(|l| l["steps"].as_array().unwrap().iter().map(|s| s["status"].clone()).collect()).collect();
    assert_eq!((code, statuses), (0, vec![vec![json!("passed"); 4]; jobs.len()]), "{v}");
    done(&dir, &home);
}

/// Names in `tmp` that start `lkc-ci-<pid>-`: what run `pid` left there.
fn left_by(tmp: &Path, pid: u32) -> Vec<String> {
    let prefix = format!("lkc-ci-{pid}-");
    std::fs::read_dir(tmp).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(&prefix)).collect()
}

/// Ctrl-C on `lkc ci` kills what its native legs run, and the next run removes what the killed one left in TMPDIR
/// (the step scripts, secrets substituted in, and their unmasked output).
#[test]
fn sigint_kills_native_steps() {
    use std::os::unix::process::ExitStatusExt;
    if !native_only() {
        return;
    }
    let wf = "on: pull_request\njobs:\n  slow:\n    runs-on: macos-latest\n    steps:\n      - run: sleep 300 & echo $! > \"$HOME/sleep.pid\"; wait\n";
    let (dir, home) = wf_repo("sigint", wf);
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let mut lkc = Command::new(env!("CARGO_BIN_EXE_lkc")).args(["ci", "--json"]).current_dir(&dir).env("HOME", &home).env("PATH", fake_path(&home, None)).env("TMPDIR", &tmp).env(NO_DOCKER.0, NO_DOCKER.1).stdout(Stdio::null()).spawn().unwrap();
    let pid_file = home.join("sleep.pid");
    let sleep: i32 = (0..400)
        .find_map(|_| {
            let pid = std::fs::read_to_string(&pid_file).ok().and_then(|s| s.trim().parse().ok());
            if pid.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            pid
        })
        .expect("the step started");
    // SAFETY: a signal to the child this test started
    unsafe { libc::kill(lkc.id() as i32, libc::SIGINT) };
    assert_eq!(lkc.wait().unwrap().signal(), Some(libc::SIGINT), "lkc still dies of the signal");
    let gone = (0..100).any(|_| {
        // SAFETY: signal 0 only checks that the process exists
        let gone = unsafe { libc::kill(sleep, 0) } != 0;
        if !gone {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        gone
    });
    assert!(gone, "the step's `sleep 300` ({sleep}) outlived lkc");
    assert!(!left_by(&tmp, lkc.id()).is_empty(), "a killed run can't clean up after itself");
    let (code, _) = lkc_ci(&dir, &home, &["--json", "--rev", "no-such-rev"], &[("TMPDIR", tmp.to_str().unwrap())]);
    assert_eq!((code, left_by(&tmp, lkc.id())), (2, vec![]), "the next run removes it");
    done(&dir, &home);
}

#[test]
fn leftovers_of_dead_runs_are_swept() {
    let (dir, home) = wf_repo("sweep", "on: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n");
    let tmp = home.join("tmp");
    let dead = {
        let mut c = Command::new("true").spawn().unwrap();
        c.wait().unwrap();
        c.id()
    };
    let me = std::process::id();
    let (dead_dir, dead_env, live_dir, not_a_run) = (format!("lkc-ci-{dead}-1-ci-t"), format!("lkc-ci-{dead}-1-ci-t.env"), format!("lkc-ci-{me}-1-ci-t"), "lkc-ci-test-1-ci-t".to_string());
    for d in [&dead_dir, &live_dir, &not_a_run] {
        std::fs::create_dir_all(tmp.join(d).join("gh")).unwrap();
        std::fs::write(tmp.join(d).join("gh/step1"), "echo s3cr3t").unwrap();
    }
    std::fs::write(tmp.join(&dead_env), "TOK=s3cr3t\n").unwrap();
    let (code, _) = lkc_ci(&dir, &home, &["--json"], &[("TMPDIR", tmp.to_str().unwrap())]);
    let there = |n: &str| tmp.join(n).exists();
    assert_eq!(code, 2);
    assert!(!there(&dead_dir) && !there(&dead_env), "a dead run's temp dir and env file are removed");
    assert!(there(&live_dir), "a running lkc's are kept");
    assert!(there(&not_a_run), "only lkc-ci-<pid>-… names are a run's");
    done(&dir, &home);
}

/// `lkc ci <args>` on a repo whose workflow would run a native step: (exit code, stdout, stderr, whether anything
/// was planned and run, which leaves `.looka/ci`).
fn ci_args(name: &str, args: &[&str]) -> (i32, String, String, bool) {
    let (dir, home) = wf_repo(name, "on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - run: echo ran\n");
    let o = lkc_ci_output(&dir, &home, args, &[NO_DOCKER]);
    let ran = dir.join(".looka/ci").exists();
    done(&dir, &home);
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned(), ran)
}

#[test]
fn ci_help_prints_usage_and_runs_nothing() {
    for flag in ["--help", "-h"] {
        let (code, out, err, ran) = ci_args(&format!("help{flag}"), &[flag]);
        assert_eq!((code, ran, err.as_str()), (0, false, ""), "{flag}: {out}{err}");
        assert!(out.starts_with("usage: lkc ci [--rev REV] [--json]\n"), "{flag}: {out}");
    }
}

#[test]
fn ci_refuses_an_unknown_option() {
    for flag in ["--bogus", "-x"] {
        let (code, out, err, ran) = ci_args(&format!("bogus{flag}"), &[flag]);
        assert_eq!((code, ran, out.as_str()), (2, false, ""), "{flag}: {err}");
        assert!(err.starts_with(&format!("lkc ci: unknown option {flag}\n")) && err.contains("usage: lkc ci"), "{flag}: {err}");
    }
}

#[test]
fn ci_refuses_a_positional_argument() {
    let (code, _, err, ran) = ci_args("extra", &["extra"]);
    assert_eq!((code, ran), (2, false), "{err}");
    assert!(err.starts_with("lkc ci: unknown option extra\n"), "{err}");
}

#[test]
fn ci_rev_needs_a_value() {
    for (i, args) in [&["--rev"][..], &["--rev="], &["--rev", "--json"]].into_iter().enumerate() {
        let (code, _, err, ran) = ci_args(&format!("rev{i}"), args);
        assert_eq!((code, ran), (2, false), "{args:?}: {err}");
        assert!(err.starts_with("lkc ci: --rev needs a revision\n"), "{args:?}: {err}");
    }
}

// ---- the container engine: which one, colima's `lkc` profile on demand, its idle stop, the CPU cap ----

/// Plays a Docker CLI: logs `<DOCKER_HOST, or ctx>|<args>` to `$HOME/docker.log`; `info` answers (4 CPUs) only at the
/// `DOCKER_HOST` `$FAKE_DOCKER_UP` names (`ctx`: none set); `ps` prints `$HOME/docker.ps`; a step takes 10 s while
/// `$HOME/docker.slow` exists; every other call plays along, so a leg passes.
const FAKE_DOCKER: &str = r#"#!/bin/sh
echo "${DOCKER_HOST:-ctx}|$*" >> "$HOME/docker.log"
case "$1" in
  info) [ "${DOCKER_HOST:-ctx}" = "$FAKE_DOCKER_UP" ] && echo 4 && exit 0; echo "Cannot connect to the Docker daemon" >&2; exit 1 ;;
  run) echo c0ffee ;;
  ps) cat "$HOME/docker.ps" 2>/dev/null ;;
  exec) case " $* " in *" -i "*) cat >/dev/null ;; *" printenv PATH "*) echo /usr/bin:/bin ;; *" bash -e "*) [ -e "$HOME/docker.slow" ] && sleep 10 ;; esac ;;
esac
exit 0
"#;

/// Plays colima: logs its args to `$HOME/colima.log`. The `lkc` profile runs while `$HOME/colima.up` exists (its socket
/// `unix://$HOME/colima.sock`), is listed beside `default` while `$HOME/colima.made` does, and fails to start while
/// `$HOME/colima.broken` does; a start takes 1 s while `$HOME/colima.slow` exists; `list` fails while
/// `$HOME/colima.listfails` does.
const FAKE_COLIMA: &str = r#"#!/bin/sh
echo "$*" >> "$HOME/colima.log"
case "$1" in
  status) [ -e "$HOME/colima.up" ] || { echo 'level=fatal msg="colima [profile=lkc] is not running"' >&2; exit 1; }
    echo "{\"display_name\":\"lkc\",\"runtime\":\"docker\",\"docker_socket\":\"unix://$HOME/colima.sock\",\"cpu\":4}" ;;
  list) [ -e "$HOME/colima.listfails" ] && exit 1; echo '{"name":"default","status":"Stopped"}'; [ -e "$HOME/colima.made" ] && echo '{"name":"lkc","status":"Stopped"}'; exit 0 ;;
  start) [ -e "$HOME/colima.slow" ] && sleep 1
    if [ -e "$HOME/colima.broken" ]; then echo 'level=info msg="starting colima"' >&2; echo 'level=fatal msg="error starting vm: boom"' >&2; exit 1; fi
    touch "$HOME/colima.up" "$HOME/colima.made" ;;
  stop) rm -f "$HOME/colima.up" ;;
esac
"#;

/// A repo with one ubuntu leg, and the PATH `lkc ci` gets: `FAKE_DOCKER`, `FAKE_COLIMA` when `colima`, then a
/// shadow of `/usr/bin` and `/bin` without `docker` or `colima`, so neither the real docker (which lives in
/// `/usr/bin` on Ubuntu) nor the real colima is reachable.
fn engine_repo(name: &str, colima: bool) -> (PathBuf, PathBuf, String) {
    let (dir, home) = wf_repo(name, "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n");
    exe(&home.join("enginebin/docker"), FAKE_DOCKER);
    if colima {
        exe(&home.join("enginebin/colima"), FAKE_COLIMA);
    }
    let sysbin = home.join("sysbin");
    std::fs::create_dir_all(&sysbin).unwrap();
    for src_dir in ["/usr/bin", "/bin"] {
        for entry in std::fs::read_dir(src_dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if name == "docker" || name == "colima" {
                continue;
            }
            let dst = sysbin.join(&name);
            if !dst.exists() {
                let _ = std::os::unix::fs::symlink(entry.path(), dst);
            }
        }
    }
    (dir, home.clone(), format!("{}:{}", home.join("enginebin").display(), sysbin.display()))
}

/// `lkc ci --json` with HOME at `home`, PATH `path`, no DOCKER_HOST or lkc knob from this process, plus `env`:
/// (exit code, stdout, stderr).
fn engine_ci(dir: &Path, home: &Path, path: &str, env: &[(&str, &str)]) -> (i32, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lkc"));
    c.args(["ci", "--json"]).current_dir(dir).env("HOME", home).env("PATH", path);
    for k in ["DOCKER_HOST", "DOCKER_CONTEXT", "LKC_CI_CPUS", "LKC_ENGINE_CPUS", "LKC_ENGINE_MEMORY_GIB", "LKC_ENGINE_IDLE_MIN"] {
        c.env_remove(k);
    }
    let o = c.envs(env.iter().copied()).output().unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn log(home: &Path, name: &str) -> String {
    std::fs::read_to_string(home.join(name)).unwrap_or_default()
}

fn cores() -> usize {
    std::thread::available_parallelism().unwrap().get()
}

/// Whether `f` holds within 20 s: what a detached process does is polled for.
fn eventually(mut f: impl FnMut() -> bool) -> bool {
    (0..200).any(|_| {
        let ok = f();
        if !ok {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        ok
    })
}

/// DOCKER_HOST, when set, is the engine as is: colima is never asked, and every docker call goes there. Each container
/// gets `--cpus`, by default half the host's cores (at least 1), at most the engine's 4.
#[test]
fn docker_host_is_the_engine_as_is() {
    let (dir, home, path) = engine_repo("enghost", true);
    let (code, out, err) = engine_ci(&dir, &home, &path, &[("DOCKER_HOST", "unix:///x.sock"), ("FAKE_DOCKER_UP", "unix:///x.sock")]);
    let docker = log(&home, "docker.log");
    assert_eq!(code, 0, "{out}{err}");
    assert!(docker.lines().all(|l| l.starts_with("unix:///x.sock|")), "{docker}");
    let run = docker.lines().find(|l| l.contains("|run -d ")).expect(&docker);
    assert!(run.contains(&format!(" --cpus={} ", (cores() / 2).clamp(1, 4))), "{run}");
    assert_eq!(log(&home, "colima.log"), "");
    done(&dir, &home);
}

/// No DOCKER_HOST and a docker context that answers (Docker Desktop open): that is the engine, colima is never asked.
/// LKC_CI_CPUS under the engine's count is the cap as given.
#[test]
fn a_docker_context_that_answers_is_the_engine() {
    let (dir, home, path) = engine_repo("engctx", true);
    let (code, out, err) = engine_ci(&dir, &home, &path, &[("FAKE_DOCKER_UP", "ctx"), ("LKC_CI_CPUS", "2.5")]);
    let docker = log(&home, "docker.log");
    assert_eq!(code, 0, "{out}{err}");
    assert!(docker.lines().all(|l| l.starts_with("ctx|")), "{docker}");
    assert!(docker.lines().find(|l| l.contains("|run -d ")).is_some_and(|l| l.contains(" --cpus=2.5 ")), "{docker}");
    assert_eq!(log(&home, "colima.log"), "");
    done(&dir, &home);
}

/// No engine answers and colima is on PATH: its `lkc` profile is created at the default size without becoming the
/// docker context (`--activate=false`), every docker call after that goes to its socket, and once the run is over a
/// detached reaper stops it when idle (`LKC_ENGINE_IDLE_MIN=0`: at once).
#[test]
fn colima_lkc_starts_on_demand_and_stops_when_idle() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, home, path) = engine_repo("engcolima", true);
    let sock = format!("unix://{}/colima.sock", home.display());
    let (code, out, err) = engine_ci(&dir, &home, &path, &[("FAKE_DOCKER_UP", &sock), ("LKC_ENGINE_IDLE_MIN", "0")]);
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(err.matches("lkc: starting the local CI engine (colima profile lkc)\n").count(), 1, "{err}");
    let start = format!("start -p lkc --cpus {} --memory 6 --disk 40 --activate=false", (cores() / 2).max(2));
    let colima = log(&home, "colima.log");
    assert_eq!(colima.lines().take(4).collect::<Vec<_>>(), ["status -p lkc --json", "list --json", start.as_str(), "status -p lkc --json"], "{colima}");
    let docker = log(&home, "docker.log");
    let lines: Vec<&str> = docker.lines().collect();
    assert_eq!(lines[..2], ["ctx|--version", "ctx|info --format {{.NCPU}}"], "the CLI, then the current context first");
    assert!(lines[2..].iter().all(|l| l.starts_with(&format!("{sock}|"))), "{docker}");
    assert!(eventually(|| log(&home, "colima.log").ends_with("stop -p lkc\n")), "the reaper did not stop it: {}", log(&home, "colima.log"));
    assert!(log(&home, "docker.log").contains(&format!("{sock}|ps --filter label=lkc.ci --format")), "it asked the engine for lkc's containers");
    let cache = std::fs::symlink_metadata(home.join(".cache/lkc")).unwrap();
    assert_eq!((cache.is_dir(), cache.permissions().mode() & 0o777), (true, 0o700));
    assert!(home.join(".cache/lkc/engine.stamp").is_file());
    done(&dir, &home);
}

/// An `lkc` profile that exists keeps its saved size unless LKC_ENGINE_CPUS or LKC_ENGINE_MEMORY_GIB say otherwise, and so
/// does one `colima list` can't tell about (failed or slow); one already running is used as it is.
#[test]
fn an_existing_lkc_profile_keeps_its_size() {
    type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, &'a str)], Option<&'a str>);
    let cases: [Case; 4] = [
        ("engmade", &["colima.made"], &[], Some("start -p lkc --activate=false")),
        ("englistfails", &["colima.listfails"], &[], Some("start -p lkc --activate=false")),
        ("engresize", &["colima.made"], &[("LKC_ENGINE_CPUS", "3"), ("LKC_ENGINE_MEMORY_GIB", "2.5")], Some("start -p lkc --cpus 3 --memory 2.5 --activate=false")),
        ("engup", &["colima.made", "colima.up"], &[], None),
    ];
    for (name, files, env, want) in cases {
        let (dir, home, path) = engine_repo(name, true);
        files.iter().for_each(|f| std::fs::write(home.join(f), "").unwrap());
        let sock = format!("unix://{}/colima.sock", home.display());
        let (code, out, err) = engine_ci(&dir, &home, &path, &[&[("FAKE_DOCKER_UP", sock.as_str()), ("LKC_ENGINE_IDLE_MIN", "0")][..], env].concat());
        assert_eq!(code, 0, "{name}: {out}{err}");
        let colima = log(&home, "colima.log");
        let starts: Vec<&str> = colima.lines().filter(|l| l.starts_with("start")).collect();
        assert_eq!(starts, want.into_iter().collect::<Vec<_>>(), "{name}: {colima}");
        assert_eq!(err.contains("starting the local CI engine"), want.is_some(), "{name}: {err}");
        done(&dir, &home);
    }
}

/// Two runs that find the profile down at once start it once: the second waits for the first's start, then finds it up.
#[test]
fn concurrent_runs_start_colima_once() {
    let (dir, home, path) = engine_repo("engtwice", true);
    let (dir2, home2) = wf_repo("engtwice2", "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n");
    std::fs::write(home.join("colima.slow"), "").unwrap();
    let sock = format!("unix://{}/colima.sock", home.display());
    // the reapers wait 6 s, past this test: a stop between the two runs would make the second start it again
    let env = [("FAKE_DOCKER_UP", sock.as_str()), ("LKC_ENGINE_IDLE_MIN", "0.1")];
    let codes: Vec<i32> = std::thread::scope(|s| [&dir, &dir2].map(|d| s.spawn(|| engine_ci(d, &home, &path, &env).0)).map(|h| h.join().unwrap()).to_vec());
    assert_eq!(codes, [0, 0]);
    let colima = log(&home, "colima.log");
    assert_eq!(colima.lines().filter(|l| l.starts_with("start")).count(), 1, "{colima}");
    done(&dir, &home);
    done(&dir2, &home2);
}

/// No docker CLI (Docker Desktop uninstalled, its symlink left dangling): not verified, before colima is asked or a
/// reaper spawned, since no engine could be used, and lkc could never see that a profile it started is idle.
#[test]
fn no_docker_cli_never_starts_colima() {
    let (dir, home, path) = engine_repo("engnocli", true);
    std::fs::remove_file(home.join("enginebin/docker")).unwrap();
    std::os::unix::fs::symlink("/nonexistent/Docker.app/docker", home.join("enginebin/docker")).unwrap();
    let (code, out, err) = engine_ci(&dir, &home, &path, &[("LKC_ENGINE_IDLE_MIN", "0")]);
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
    assert_eq!((code, &v["error"], &v["legs"]), (2, &json!("docker CLI not found (brew install docker)"), &json!([])), "{v}");
    std::thread::sleep(std::time::Duration::from_millis(1500)); // a reaper would have asked colima by now
    assert_eq!(log(&home, "colima.log"), "", "colima was asked, by the run or a reaper");
    done(&dir, &home);
}

/// A `~/.cache/lkc` lkc can't hold its stamp in (here a symlink) leaves no reaper able to stop a profile: colima's is not
/// used, and the run says why.
#[test]
fn colima_is_not_used_without_a_stamp_to_hold() {
    let (dir, home, path) = engine_repo("engnostamp", true);
    let elsewhere = home.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::create_dir_all(home.join(".cache")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, home.join(".cache/lkc")).unwrap();
    let (code, out, err) = engine_ci(&dir, &home, &path, &[("LKC_ENGINE_IDLE_MIN", "0")]);
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
    assert_eq!((code, &v["legs"]), (2, &json!([])), "{v}");
    assert!(v["error"].as_str().is_some_and(|e| e.starts_with("colima's lkc profile can't be used: lkc can't hold ") && e.contains("engine.stamp")), "{v}");
    assert_eq!(log(&home, "colima.log"), "", "colima was asked");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "written through the link");
    done(&dir, &home);
}

/// A reaper that can't ask the engine for its containers (no docker CLI) stops a stale profile anyway after a few looks
/// in a row, rather than keep it up for good.
#[test]
fn the_reaper_stops_a_stale_profile_it_cant_ask() {
    let (dir, home, path) = engine_repo("reapnocli", true);
    std::fs::remove_file(home.join("enginebin/docker")).unwrap();
    std::fs::write(home.join("colima.up"), "").unwrap();
    std::fs::create_dir_all(home.join(".cache/lkc")).unwrap();
    std::fs::write(home.join(".cache/lkc/engine.stamp"), "").unwrap();
    let mut reaper = Command::new(env!("CARGO_BIN_EXE_lkc")).arg("ci-reap").env("HOME", &home).env("PATH", &path).env("LKC_ENGINE_IDLE_MIN", "0").spawn().unwrap();
    let exited = eventually(|| reaper.try_wait().unwrap().is_some());
    let _ = reaper.kill(); // a reaper that never stops would outlive the test
    let colima = log(&home, "colima.log");
    assert!(exited && colima.ends_with("stop -p lkc\n"), "{colima}");
    assert_eq!(colima.matches("status -p lkc --json").count(), 5, "five looks first: {colima}");
    done(&dir, &home);
}

/// No engine and no colima: not verified, saying what would fix it. A colima that fails to start: its last line.
#[test]
fn no_engine_is_not_verified_and_says_why() {
    let (dir, home, path) = engine_repo("engnone", false);
    let (code, out, _) = engine_ci(&dir, &home, &path, &[]);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((code, &v["legs"]), (2, &json!([])), "{v}");
    assert_eq!(v["error"], json!("docker is not running: Cannot connect to the Docker daemon; start Docker Desktop, or install colima (brew install colima)"));
    done(&dir, &home);
    let (dir, home, path) = engine_repo("engbroken", true);
    std::fs::write(home.join("colima.broken"), "").unwrap();
    let (code, out, _) = engine_ci(&dir, &home, &path, &[("LKC_ENGINE_IDLE_MIN", "0")]);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((code, &v["legs"]), (2, &json!([])), "{v}");
    assert_eq!(v["error"], json!("docker is not running: colima start -p lkc: level=fatal msg=\"error starting vm: boom\""));
    done(&dir, &home);
}

/// A CPU or engine knob that is not a positive number stops `lkc ci` before anything runs, exit 2.
#[test]
fn a_bad_cpu_or_engine_knob_exits_2_before_anything_runs() {
    for (i, (k, v)) in [("LKC_CI_CPUS", "0"), ("LKC_CI_CPUS", "two"), ("LKC_CI_CPUS", "inf"), ("LKC_ENGINE_CPUS", "1.5"), ("LKC_ENGINE_MEMORY_GIB", "-6"), ("LKC_ENGINE_IDLE_MIN", "soon")].into_iter().enumerate() {
        let (dir, home, path) = engine_repo(&format!("engbad{i}"), true);
        let (code, out, err) = engine_ci(&dir, &home, &path, &[("FAKE_DOCKER_UP", "ctx"), (k, v)]);
        assert_eq!((code, out.as_str()), (2, ""), "{k}={v}: {err}");
        assert!(err.starts_with(&format!("lkc ci: {k} must be ")) && err.contains(&format!("{v:?}")), "{k}={v}: {err}");
        assert_eq!((log(&home, "docker.log"), dir.join(".looka/ci").exists()), (String::new(), false), "{k}={v}: something ran");
        done(&dir, &home);
    }
}

/// `flock(op)` on `path`, which must exist; whether it was granted.
fn flock(path: &Path, op: i32) -> Option<std::fs::File> {
    let f = std::fs::File::open(path).ok()?;
    // SAFETY: flock(2) on a file this test holds open
    (unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&f), op) } == 0).then_some(f)
}

/// `lkc ci-reap`, which a run leaves once it uses colima's `lkc` profile: one lives at a time, it stops the profile only
/// when no run holds the stamp and no lkc run's container runs there (one a killed run left doesn't count), and it
/// re-arms until then rather than quit. It is no command `lkc help` lists.
#[test]
fn the_reaper_stops_lkc_only_when_nothing_uses_it() {
    use std::time::{Duration, Instant};
    let (dir, home, path) = engine_repo("reap", true);
    std::fs::write(home.join("colima.up"), "").unwrap();
    let stamp = home.join(".cache/lkc/engine.stamp");
    std::fs::create_dir_all(stamp.parent().unwrap()).unwrap();
    std::fs::write(&stamp, "").unwrap();
    let reaper = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lkc"));
        c.arg("ci-reap").env("HOME", &home).env("PATH", &path).env("LKC_ENGINE_IDLE_MIN", "0").stdout(Stdio::null()).stderr(Stdio::null());
        c
    };
    let stopped = || log(&home, "colima.log").contains("stop -p lkc");
    // a container of an lkc that still runs: this test's pid stands in
    std::fs::write(home.join("docker.ps"), format!("{}\n", std::process::id())).unwrap();
    let mut first = reaper().spawn().unwrap();
    let lock = home.join(".cache/lkc/reaper.lock");
    assert!(eventually(|| lock.exists() && flock(&lock, libc::LOCK_EX | libc::LOCK_NB).is_none()), "the reaper holds its lock");
    let t = Instant::now();
    assert!(reaper().status().unwrap().success());
    assert!(t.elapsed() < Duration::from_secs(1), "a second reaper exits at once: {:?}", t.elapsed());
    let ps = format!("unix://{}/colima.sock|ps --filter label=lkc.ci --format", home.display());
    assert!(eventually(|| log(&home, "docker.log").matches(&ps).count() >= 2), "it re-arms: {}", log(&home, "docker.log"));
    assert!(!stopped() && first.try_wait().unwrap().is_none(), "an lkc run's container runs");
    let held = flock(&stamp, libc::LOCK_SH).unwrap();
    std::fs::remove_file(home.join("docker.ps")).unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!stopped() && first.try_wait().unwrap().is_none(), "a run holds the stamp");
    drop(held);
    let dead = {
        let mut c = Command::new("true").spawn().unwrap();
        c.wait().unwrap();
        c.id()
    };
    std::fs::write(home.join("docker.ps"), format!("{dead}\n")).unwrap();
    assert!(eventually(stopped), "a killed run's container: nothing uses the engine");
    assert!(eventually(|| first.try_wait().unwrap().is_some()), "it exits once it stopped the profile");
    let help = Command::new(env!("CARGO_BIN_EXE_lkc")).arg("help").output().unwrap();
    assert!(!String::from_utf8_lossy(&help.stdout).contains("ci-reap"));
    done(&dir, &home);
}

/// A run stopped by Ctrl-C mid-step still leaves a reaper, spawned when the run chose colima's profile; the container
/// it left running doesn't keep the engine up once its lkc is gone.
#[test]
fn a_run_stopped_by_ctrl_c_still_leaves_a_reaper() {
    use std::os::unix::process::ExitStatusExt;
    let (dir, home, path) = engine_repo("engsigint", true);
    for f in ["colima.made", "colima.up", "docker.slow"] {
        std::fs::write(home.join(f), "").unwrap();
    }
    let sock = format!("unix://{}/colima.sock", home.display());
    let mut c = Command::new(env!("CARGO_BIN_EXE_lkc"));
    c.args(["ci", "--json"]).current_dir(&dir).env("HOME", &home).env("PATH", &path).env("FAKE_DOCKER_UP", &sock).env("LKC_ENGINE_IDLE_MIN", "0");
    for k in ["DOCKER_HOST", "DOCKER_CONTEXT", "LKC_CI_CPUS", "LKC_ENGINE_CPUS", "LKC_ENGINE_MEMORY_GIB"] {
        c.env_remove(k);
    }
    let mut lkc = c.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    assert!(eventually(|| log(&home, "docker.log").contains(" bash -e ")), "the step started: {}", log(&home, "docker.log"));
    std::fs::write(home.join("docker.ps"), format!("{}\n", lkc.id())).unwrap(); // the leg's container, as docker ps lists it
    // SAFETY: a signal to the child this test started
    unsafe { libc::kill(lkc.id() as i32, libc::SIGINT) };
    assert_eq!(lkc.wait().unwrap().signal(), Some(libc::SIGINT));
    assert!(eventually(|| log(&home, "colima.log").contains("stop -p lkc")), "no reaper stopped it: {}", log(&home, "colima.log"));
    done(&dir, &home);
}
