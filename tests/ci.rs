//! `lkc ci` against a real Docker daemon. lkc is a binary crate, so the modules under test are compiled in here.
//! Every test prints `skipped: docker is not running` and returns when `docker info` fails.
#[allow(dead_code)]
#[path = "../src/ci_run.rs"]
mod ci_run;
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
    let o = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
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
    let mut legs = workflow::plan(dir, "HEAD", &Map::new()).unwrap();
    assert_eq!(legs.len(), 1);
    legs.remove(0)
}

fn run_id(name: &str) -> String {
    format!("t{}-{name}", std::process::id())
}

fn run(name: &str, steps: &[&str], env: &[(&str, &str)]) -> Step {
    let env = env.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
    Step { name: name.into(), line: 1, kind: StepKind::Run { script: steps.join("\n"), shell: "bash -e {0}".into(), wd: None, env }, continue_on_error: false, warnings: vec![] }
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
    assert_eq!(log, format!(".looka/ci/{}/ci-test/6.log", &sha[..12]));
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
    assert_eq!(r.steps[0].reason.as_deref(), Some("timeout"));
    assert_eq!(left_over(&id), "");
    let _ = std::fs::remove_dir_all(&dir);
}
