//! Runs one planned Linux leg of a workflow in a clean container: the commit checked out and streamed in, the
//! services in the container's network namespace, each `run:` step through `docker exec`. Logs, every secret masked,
//! go to `.looka/ci/<sha12>/<leg key>/<n>.log`. Every container a leg starts is removed when it ends.

use crate::ci_steps::{self, Host};
use crate::expr;
use crate::safe;
use crate::workflow::{self, Leg, StepKind, Where};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepResult {
    pub name: String,
    pub line: usize,
    /// passed|failed|skipped|not-run
    pub status: String,
    pub exit_code: Option<i32>,
    pub continue_on_error: bool,
    pub reason: Option<String>,
    pub duration_ms: u64,
    /// `.looka/ci/<sha12>/<key>/<n>.log`, from the root
    pub log: Option<String>,
    pub warnings: Vec<String>,
    /// the leg's deadline stopped it: lkc's own flag, as `reason` is masked and a secret could hide the word
    #[serde(skip)]
    pub timed_out: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegResult {
    pub workflow: String,
    pub job: String,
    pub job_line: usize,
    pub matrix: Map<String, Value>,
    #[serde(rename = "where")]
    pub at: String,
    pub image: Option<String>,
    pub reason: Option<String>,
    pub steps: Vec<StepResult>,
}

/// Named volumes at each package manager's default cache dir, shared across repos: the stores are content-addressed.
const CACHES: [&str; 4] = ["lkc-ci-npm:/root/.npm", "lkc-ci-pip:/root/.cache/pip", "lkc-ci-cargo:/usr/local/cargo/registry", "lkc-ci-go:/go/pkg/mod"];

/// `--cpus` of every job and service container, set once the engine is known (`ci_engine`); unset, no cap.
pub static CPUS: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// `--cpus=<CPUS>`, when set.
fn cpu_cap() -> Option<String> {
    CPUS.get().map(|n| format!("--cpus={n}"))
}

pub fn where_str(w: Where) -> &'static str {
    match w {
        Where::Docker => "docker",
        Where::Native => "native",
        Where::GithubOnly => "github-only",
        Where::NotRun => "not-run",
    }
}

/// `<workflow file stem>-<leg id>-<idx>`, safe as a path component and in a container name: anything outside
/// `[A-Za-z0-9._-]` becomes `_`. `idx`, the leg's index in the plan, keeps it unique: `ci.yml` and `ci.yaml` share a
/// stem, and repo-controlled matrix values can sanitise alike.
pub fn leg_key(workflow: &str, id: &str, idx: usize) -> String {
    let stem = Path::new(workflow).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{stem}-{id}-{idx}").chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect()
}

/// Every non-empty secret value and each line of a multiline one, longest first, as GitHub registers them for masking.
pub fn masks(secrets: &Map<String, Value>) -> Vec<String> {
    let mut m: Vec<String> = secrets.values().filter_map(Value::as_str).flat_map(|s| std::iter::once(s).chain(s.lines())).filter(|s| !s.trim().is_empty()).map(str::to_string).collect();
    m.sort_by_key(|s| std::cmp::Reverse(s.len()));
    m.dedup();
    m
}

pub fn mask(s: &str, masks: &[String]) -> String {
    masks.iter().fold(s.to_string(), |acc, m| acc.replace(m.as_str(), "***"))
}

/// What a failed command said: BuildKit's `ERROR:` line, else its first stderr line.
fn why(stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr);
    let mut lines = s.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.clone().next().unwrap_or("failed with no output");
    lines.find(|l| l.starts_with("ERROR")).unwrap_or(first).to_string()
}

fn output(c: &mut Command) -> Result<String, String> {
    let o = c.output().map_err(|e| format!("{}: {e}", c.get_program().to_string_lossy()))?;
    if o.status.success() { Ok(String::from_utf8_lossy(&o.stdout).into_owned()) } else { Err(why(&o.stderr)) }
}

pub fn docker(args: &[&str]) -> Result<String, String> {
    output(Command::new("docker").args(args))
}

/// `c` with `input` on its stdin, until `deadline`: its stdout, or `Err("timeout")` with `c` killed once the deadline
/// passes. Only for commands that read all of `input` before writing much.
pub fn feed(c: &mut Command, input: &[u8], deadline: Instant) -> Result<String, String> {
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("{}: {e}", c.get_program().to_string_lossy()))?;
    let _ = child.stdin.take().map(|mut i| i.write_all(input)); // dropped here: EOF
    let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
    // ponytail: polls every 50 ms, which a command this runs (shasum, docker pull/build/cp) never notices
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => break s,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timeout".into());
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    if status.success() { Ok(String::from_utf8_lossy(&out).into_owned()) } else { Err(why(&err)) }
}

/// Everything `pipe` gives, read on a thread of its own, so a full pipe never blocks the command writing to it.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut b = vec![];
        let _ = pipe.map(|mut p| p.read_to_end(&mut b));
        b
    })
}

/// What failed in `what`, the timeout said as such: `timeout: image`, `image: <docker's error>`.
fn failed_in(what: &str) -> impl Fn(String) -> String + '_ {
    move |e| if e == "timeout" { format!("timeout: {what}") } else { format!("{what}: {e}") }
}

/// `img`, pulled unless it is already here: a leg starts from the image this host has, with no network wait. Until
/// `deadline`.
// ponytail: a tag that moved upstream (node:22 on a new patch) stays at the local one; `docker pull` it to refresh
fn pulled(img: &str, deadline: Instant) -> Result<(), String> {
    if docker(&["image", "inspect", "--format", "{{.Id}}", img]).is_ok() {
        return Ok(());
    }
    feed(Command::new("docker").args(["pull", "-q", img]), b"", deadline).map(drop)
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether process `pid` exists: `kill(pid, 0)` fails with ESRCH only when it doesn't (EPERM: it does, another
/// user's). A missing or odd pid is no owner (0 and negatives would name process groups).
// ponytail: a recycled pid keeps an orphan until that process exits; harmless, the next sweep gets it
pub fn alive(pid: &str) -> bool {
    match pid.trim().parse::<i32>() {
        // SAFETY: signal 0 only checks that the process exists; nothing is sent
        Ok(p) if p > 0 => (unsafe { libc::kill(p, 0) }) == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH),
        _ => false,
    }
}

/// The id in a `docker ps` row (`id`, `lkc.ci`, `lkc.ci.started`, `lkc.ci.pid`, tab-separated) when the container is
/// an orphan: over an hour old, not this run's, and the lkc process that started it is gone. Age alone is not
/// enough: a leg runs for up to 6 h, and another lkc may be running one.
fn orphan<'a>(row: &'a str, run_id: &str, cutoff: u64) -> Option<&'a str> {
    let v: Vec<&str> = row.split('\t').collect();
    let [id, run, started, pid] = v[..] else { return None };
    let old = started.trim().parse::<u64>().is_ok_and(|t| t < cutoff);
    (old && run != run_id && !alive(pid)).then_some(id)
}

/// Removes what earlier runs left behind when killed before their cleanup. Only containers labelled `lkc.ci`.
fn sweep(run_id: &str) {
    let format = "{{.ID}}\t{{.Label \"lkc.ci\"}}\t{{.Label \"lkc.ci.started\"}}\t{{.Label \"lkc.ci.pid\"}}";
    let Ok(rows) = docker(&["ps", "-a", "--filter", "label=lkc.ci", "--format", format]) else { return };
    let cutoff = now_secs().saturating_sub(3600);
    let gone: Vec<&str> = rows.lines().filter_map(|r| orphan(r, run_id, cutoff)).collect();
    if !gone.is_empty() {
        let _ = docker(&[&["rm", "-f", "-v"][..], &gone].concat());
    }
}

/// Removes the leg's containers, services included, however `run_docker` returns. Filtered by leg as well as run:
/// legs of one run go two at a time and must not remove each other's.
struct Cleanup([String; 2]);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let ids = docker(&["ps", "-aq", "--filter", &self.0[0], "--filter", &self.0[1]]).unwrap_or_default();
        let ids: Vec<&str> = ids.split_whitespace().collect();
        if !ids.is_empty() {
            let _ = docker(&[&["rm", "-f", "-v"][..], &ids].concat());
        }
    }
}

/// A `--env-file` (mode 0600, removed on drop), so env values, secrets among them, stay off every command line. The
/// format has no escapes: a value with a line break is listed by name only and handed over in the docker CLI's env.
struct EnvFile {
    path: PathBuf,
    by_name: Vec<(String, String)>,
}

impl EnvFile {
    fn new(path: &Path, env: &BTreeMap<String, String>) -> Result<EnvFile, String> {
        let err = |e: std::io::Error| format!("{}: {e}", path.display());
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).map_err(err)?;
        let mut ef = EnvFile { path: path.to_path_buf(), by_name: vec![] };
        let mut text = String::new();
        for (k, v) in env {
            if v.contains(['\n', '\r']) {
                text += &format!("{k}\n");
                ef.by_name.push((k.clone(), v.clone()));
            } else {
                text += &format!("{k}={v}\n");
            }
        }
        f.write_all(text.as_bytes()).map_err(err)?;
        Ok(ef)
    }

    fn pass<'c>(&self, c: &'c mut Command) -> &'c mut Command {
        c.arg("--env-file").arg(&self.path).envs(self.by_name.iter().map(|(k, v)| (k, v)))
    }
}

impl Drop for EnvFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The leg as planned, nothing run: each step `not-run`, or `skipped` with the planner's reason. A step is reported
/// continue-on-error when it or its job is.
pub fn planned(leg: &Leg, masks: &[String]) -> LegResult {
    let steps = leg
        .steps
        .iter()
        .map(|s| {
            let skip = match &s.kind {
                StepKind::Skip(r) => Some(mask(r, masks)),
                _ => None,
            };
            let status = if skip.is_some() { "skipped" } else { "not-run" };
            StepResult { name: mask(&s.name, masks), line: s.line, status: status.into(), exit_code: None, continue_on_error: s.continue_on_error || leg.continue_on_error, reason: skip, duration_ms: 0, log: None, warnings: s.warnings.clone(), timed_out: false }
        })
        .collect();
    LegResult { workflow: leg.workflow.clone(), job: leg.job.clone(), job_line: leg.job_line, matrix: leg.matrix.clone(), at: where_str(leg.at).into(), image: leg.image.clone(), reason: leg.reason.as_deref().map(|r| mask(r, masks)), steps }
}

/// The repo's top dir and the full sha of `rev`.
pub fn commit(root: &Path, rev: &str) -> Result<(PathBuf, String), String> {
    if rev.is_empty() || rev.starts_with('-') {
        return Err(format!("{rev}: not a revision"));
    }
    let sha = workflow::git_line(root, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")]).map_err(|_| format!("{rev}: not a commit"))?;
    Ok((PathBuf::from(workflow::git_line(root, &["rev-parse", "--show-toplevel"])?), sha))
}

/// A name docker accepts in an image path: lowercase alphanumerics joined by `-`.
fn tag_part(s: &str) -> String {
    let t: String = s.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let t = t.trim_matches('-');
    if t.is_empty() { "x".into() } else { t.into() }
}

/// The leg's image (`pulled`); or its `.looka/ci/<job>.Dockerfile` at the commit, built without a context and tagged
/// `lkc-ci/<repo>/<job>:<sha256 of the file, 12 chars>`. Until `deadline`: killing `docker build` cancels it.
fn image(leg: &Leg, top: &Path, sha: &str, deadline: Instant) -> Result<String, String> {
    let Some(df) = &leg.dockerfile else {
        let img = leg.image.as_deref().ok_or("needs-image")?;
        return pulled(img, deadline).map(|_| img.to_string());
    };
    let text = workflow::git(top, &["show", &format!("{sha}:{df}")])?;
    let hash = feed(Command::new("shasum").args(["-a", "256"]), &text, deadline)?;
    let repo = top.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tag = format!("lkc-ci/{}/{}:{}", tag_part(&repo), tag_part(&leg.job), hash.get(..12).ok_or("shasum: no digest")?);
    feed(Command::new("docker").args(["build", "-q", "-t", &tag, "-"]), &text, deadline)?;
    Ok(tag)
}

/// The commit in `dir` as `actions/checkout` leaves it with its defaults, `fetch-depth: 1` and `lfs: false` (never the
/// working tree). The files are read into a throwaway index and checked out of it (`git archive` would apply
/// `export-ignore` and `export-subst`; a checkout doesn't), LFS files as their pointers, as actions/checkout leaves them
/// (a smudge would go to the network and cache into the source's `.git/lfs`); then `dir/.git` gets the commit.
pub fn checkout(top: &Path, sha: &str, dir: &Path) -> Result<(), String> {
    let mut index = dir.as_os_str().to_owned();
    index.push(".index");
    let mut prefix = std::ffi::OsString::from("--prefix=");
    prefix.push(dir);
    prefix.push("/");
    let env = [("GIT_INDEX_FILE", index.as_os_str()), ("GIT_LFS_SKIP_SMUDGE", "1".as_ref())];
    let done = git_at(top, &env, &["read-tree", sha]).and_then(|_| git_at(top, &env, &["checkout-index".as_ref(), "-a".as_ref(), prefix.as_os_str()]));
    let _ = std::fs::remove_file(&index);
    done.and_then(|_| clone_one(top, sha, dir))
}

/// `git -C <at> <args>` that takes nothing from around it: no `GIT_*` env (lkc may run from a git hook, whose absolute
/// `GIT_DIR` or `GIT_INDEX_FILE` would aim it at the source repo), none of the user's hooks, and no reflog, which would
/// hold the user's name.
fn git_cmd<S: AsRef<std::ffi::OsStr>>(at: &Path, args: &[S]) -> Command {
    let mut c = Command::new("git");
    c.args(["-c", "core.hooksPath=/dev/null", "-c", "core.logAllRefUpdates=false", "-C"]).arg(at).args(args);
    for (k, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("GIT_")) {
        c.env_remove(k);
    }
    c
}

/// `git_cmd` with `env` on top, run.
fn git_at<S: AsRef<std::ffi::OsStr>>(at: &Path, env: &[(&str, &std::ffi::OsStr)], args: &[S]) -> Result<(), String> {
    let o = git_cmd(at, args).envs(env.iter().copied()).output().map_err(|e| format!("git: {e}"))?;
    let name = args.first().map_or(String::new(), |a| a.as_ref().to_string_lossy().into_owned());
    if o.status.success() { Ok(()) } else { Err(format!("git {name}: {}", why(&o.stderr))) }
}

/// `dir/.git`, a shallow repo of the one commit: HEAD detached at it, an index that matches the files already in `dir`,
/// and `origin` the GitHub URL `github.repository` comes from (none without one). The commit is fetched from `top`,
/// whose upload-pack hands over a commit no ref points at only when told to; `top` gets no object, ref or config. No
/// alternates: the container can't see `top`, and a native workspace must not need it afterwards. Nothing of this host
/// goes in: no template, no `FETCH_HEAD` (the source's path), no reflog.
fn clone_one(top: &Path, sha: &str, dir: &Path) -> Result<(), String> {
    let git = |args: &[&str]| git_at(dir, &[], args);
    git(&["init", "-q", "--template="])?;
    git(&["fetch", "-q", "--no-write-fetch-head", "--depth=1", "--no-tags", "--upload-pack=git -c uploadpack.allowAnySHA1InWant=true upload-pack", &top.to_string_lossy(), sha])?;
    git(&["update-ref", "--no-deref", "HEAD", sha])?;
    git(&["read-tree", "HEAD"])?;
    git(&["update-index", "-q", "--refresh"])?;
    let origin = workflow::git_line(top, &["config", "--get", "remote.origin.url"]).unwrap_or_default();
    match workflow::repo_slug(&origin) {
        slug if origin.contains("github.com") && !slug.is_empty() => git(&["remote", "add", "origin", &format!("https://github.com/{slug}")]),
        _ => Ok(()),
    }
}

/// For a Docker leg, before `dir` is streamed: no `core.ignorecase` or `core.precomposeunicode`, which `git init` writes
/// on a Mac and a Linux runner's checkout doesn't have (`ignorecase` would make `Foo` and `foo` one path). Done here, so
/// an image without git gets the same config.
fn linux_config(dir: &Path) -> Result<(), String> {
    for key in ["core.ignorecase", "core.precomposeunicode"] {
        let o = git_cmd(dir, &["config", "--unset", key]).output().map_err(|e| format!("git: {e}"))?;
        if !matches!(o.status.code(), Some(0 | 5)) {
            return Err(format!("git config --unset {key}: {}", why(&o.stderr))); // 5: it wasn't set, as on a Linux host
        }
    }
    Ok(())
}

/// Run in the job container once the workspace is in: the index's stat data, which tar can't carry, refreshed where
/// the files now are. Best effort: an image without git, or whose git refuses `/work` (another user's files, "dubious
/// ownership"), has steps that may never use git, and a failure here would fail the leg for them.
const IN_CONTAINER: &str = "git update-index -q --refresh 2>/dev/null || :";

/// `tar -c | docker exec -i <c> tar -x` from `dir` into `/work`: the files root's and without macOS metadata (`._*`
/// files, xattrs), as on a runner.
fn stream(dir: &Path, c: &str) -> Result<(), String> {
    // the system's bsdtar on a Mac, whose flags these are: a GNU tar first on PATH would refuse them
    let mut tar = Command::new(if cfg!(target_os = "macos") { "/usr/bin/tar" } else { "tar" });
    tar.arg("-C").arg(dir).env("COPYFILE_DISABLE", "1");
    if cfg!(target_os = "macos") {
        tar.args(["--no-xattrs", "--no-mac-metadata"]); // GNU tar stores neither by default
    }
    let mut tar = tar.args(["-cf", "-", "."]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("tar: {e}"))?;
    let x = Command::new("docker").args(["exec", "-i", c, "tar", "-x", "--no-same-owner", "-C", "/work"]).stdin(tar.stdout.take().ok_or("tar: no stdout")?).output();
    let tar = tar.wait_with_output().map_err(|e| format!("tar: {e}"))?;
    if !tar.status.success() {
        return Err(format!("tar: {}", why(&tar.stderr)));
    }
    let x = x.map_err(|e| format!("docker: {e}"))?;
    if !x.status.success() {
        return Err(format!("workspace: {}", why(&x.stderr)));
    }
    Ok(())
}

/// The commit checked out on this host in `dir` with a Linux git config, then streamed into the container and
/// `IN_CONTAINER` run there, as the image's user, whom tar extracted as and the steps run as (root in every mapped
/// image); `dir` is removed whatever happens.
fn workspace(top: &Path, sha: &str, c: &str, dir: &Path) -> Result<(), String> {
    // create, not create_all: a dir that is already there is not ours to remove
    std::fs::DirBuilder::new().mode(0o700).create(dir).map_err(|e| format!("workspace: {}: {e}", dir.display()))?;
    let fix = || docker(&["exec", "-w", "/work", c, "sh", "-c", IN_CONTAINER]).map(drop).map_err(|e| format!("workspace: {e}"));
    let done = checkout(top, sha, dir).and_then(|_| linux_config(dir)).and_then(|_| stream(dir, c)).and_then(|_| fix());
    let _ = std::fs::remove_dir_all(dir);
    done
}

/// Polls a service's health check every second, for up to 60 s.
fn healthy(id: &str) -> Result<(), String> {
    for _ in 0..60 {
        let s = docker(&["inspect", "-f", "{{.State.Status}} {{.State.Health.Status}}", id])?;
        match s.trim().split_once(' ') {
            Some(("running", "healthy")) => return Ok(()),
            Some(("running", _)) => std::thread::sleep(Duration::from_secs(1)),
            _ => return Err(format!("stopped before it was healthy ({})", s.trim())),
        }
    }
    Err("not healthy after 60s".into())
}

/// Each service joins the job container's network namespace, so `localhost:<port>` reaches it as on a runner;
/// then every one with a health check is waited for. Its image is `pulled` until `deadline`.
fn services(leg: &Leg, c: &str, labels: &[String], tmp: &Path, deadline: Instant) -> Result<(), String> {
    let net = format!("container:{c}");
    let mut started = vec![];
    for s in &leg.services {
        let what = format!("service {}", s.name);
        pulled(&s.image, deadline).map_err(failed_in(&what))?;
        let env: BTreeMap<String, String> = s.env.iter().map(|(k, v)| (k.clone(), expr::text(v))).collect();
        let f = EnvFile::new(tmp, &env)?;
        let mut cmd = Command::new("docker");
        f.pass(cmd.args(["run", "-d", "--network", &net]).args(labels).args(cpu_cap()));
        if let Some(h) = &s.health {
            cmd.args(["--health-cmd", h, "--health-interval", "1s"]); // the planner keeps the command only
        }
        let id = output(cmd.arg(&s.image)).map_err(failed_in(&what))?;
        started.push((s, id.trim().to_string()));
    }
    for (s, id) in started.iter().filter(|(s, _)| s.health.is_some()) {
        healthy(id).map_err(|e| format!("service {}: {e}", s.name))?;
    }
    Ok(())
}

/// The job container (idle, the caches mounted), the commit in `/work`, then the services. Images are pulled or built
/// until `deadline`, the leg's: past it the leg is not run, `timeout: image`.
// ponytail: streaming the workspace and the 60 s health wait are not bounded by it; both end on their own
fn setup(top: &Path, sha: &str, leg: &Leg, out: &mut LegResult, at: &Container, labels: &[String]) -> Result<(), String> {
    let Container { c, tmp, deadline } = *at;
    let img = image(leg, top, sha, deadline).map_err(failed_in("image"))?;
    out.image = Some(img.clone());
    let mut run = Command::new("docker");
    run.args(["run", "-d", "--name", c, "-w", "/work"]).args(labels).args(cpu_cap());
    for v in CACHES {
        run.args(["-v", v]);
    }
    output(run.args([img.as_str(), "sleep", "infinity"]))?;
    docker(&["exec", c, "mkdir", "-p", "/tmp/gh", "/tmp/runner"])?;
    workspace(top, sha, c, &std::env::temp_dir().join(format!("{c}.work")))?;
    services(leg, c, labels, tmp, deadline)
}

/// One `run:` step. The script goes to `/tmp/gh/step<n>` and the shell's command line is GitHub's, `{0}` being that
/// file, so neither the script nor its env shows up in `ps`. (exit code, stdout and stderr together, timed out)
/// Until `deadline`, the leg's or the step's own: past the step's, the process inside goes on until the container does.
fn exec(c: &str, n: usize, script: &str, shell: &str, wd: &str, env: &EnvFile, deadline: Instant) -> Result<(Option<i32>, Vec<u8>, bool), String> {
    let file = format!("/tmp/gh/step{n}");
    if let Err(e) = feed(Command::new("docker").args(["exec", "-i", c, "cp", "/dev/stdin", &file]), script.as_bytes(), deadline) {
        return if e == "timeout" { Ok((None, vec![], true)) } else { Err(e) }; // the leg's time ran out before the step
    }
    let (mut r, w) = std::io::pipe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new("docker");
    env.pass(cmd.args(["exec", "-w", wd]));
    // ponytail: split on whitespace, so a template with a quoted argument (`pwsh -command ". '{0}'"`) breaks
    cmd.arg(c).args(shell.split_whitespace().map(|a| a.replace("{0}", &file)));
    cmd.stdin(Stdio::null()).stdout(w.try_clone().map_err(|e| e.to_string())?).stderr(w);
    let mut child = cmd.spawn().map_err(|e| format!("docker: {e}"))?;
    drop(cmd); // its copies of the pipe's write end, or the read never ends
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut b = vec![];
        let _ = r.read_to_end(&mut b);
        let _ = tx.send(b);
    });
    let (log, timed_out) = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(b) => (b, false),
        Err(_) => {
            let _ = child.kill(); // the process inside goes with the container
            (rx.recv().unwrap_or_default(), true)
        }
    };
    let code = child.wait().map_err(|e| e.to_string())?.code();
    Ok((code.filter(|_| !timed_out), log, timed_out))
}

/// The job container `c`; each step's env goes in through an `EnvFile` at `tmp`.
struct Container<'a> {
    c: &'a str,
    tmp: &'a Path,
    deadline: Instant,
}

impl Host for Container<'_> {
    fn runner(&self) -> [&str; 5] {
        ["/work", "Linux", "ARM64", "/tmp/gh", "/tmp/runner"]
    }

    fn deadline(&self) -> Instant {
        self.deadline
    }

    fn exec(&self, n: usize, script: &str, shell: &str, wd: &str, env: &BTreeMap<String, String>, until: Instant) -> Result<(Option<i32>, Vec<u8>, bool), String> {
        EnvFile::new(self.tmp, env).and_then(|f| exec(self.c, n, script, shell, wd, &f, until))
    }

    fn read(&self, path: &str) -> String {
        docker(&["exec", self.c, "cat", path]).unwrap_or_default() // unwritten: no file
    }

    fn base_path(&self) -> Result<String, String> {
        docker(&["exec", self.c, "printenv", "PATH"])
    }
}

/// Runs a planned `Docker` leg; any other leg comes back as planned, with nothing run. `idx` is the leg's index in the
/// plan (in its key) and every non-empty value in `secrets` is masked as `***` in logs and in the result.
pub fn run_docker(root: &Path, rev: &str, run_id: &str, idx: usize, leg: &Leg, secrets: &Map<String, Value>) -> LegResult {
    let deadline = Instant::now() + Duration::from_secs(leg.timeout_min.min(360) * 60); // GitHub's own cap: 6 h
    sweep(run_id);
    let masks = masks(secrets);
    let mut out = planned(leg, &masks);
    if leg.at != Where::Docker {
        return out;
    }
    let key = leg_key(&leg.workflow, &leg.id, idx);
    let c = format!("lkc-ci-{run_id}-{key}");
    let tmp = std::env::temp_dir().join(format!("{c}.env"));
    let _cleanup = Cleanup([format!("label=lkc.ci={run_id}"), format!("label=lkc.ci.leg={key}")]);
    let at = Container { c: &c, tmp: &tmp, deadline };
    let labels: Vec<String> = [format!("lkc.ci={run_id}"), format!("lkc.ci.leg={key}"), format!("lkc.ci.started={}", now_secs()), format!("lkc.ci.pid={}", std::process::id())].into_iter().flat_map(|l| ["--label".to_string(), l]).collect();
    let ready = commit(root, rev).and_then(|(top, sha)| {
        let logs = safe::looka_dir(root, &format!("ci/{}/{key}", &sha[..12]))?; // before any container: a refusal costs nothing
        setup(&top, &sha, leg, &mut out, &at, &labels).map(|_| (sha, logs))
    });
    let (sha, logs) = match ready {
        Ok(x) => x,
        Err(e) => {
            out.at = where_str(Where::NotRun).into();
            out.reason = Some(mask(&e, &masks));
            return out;
        }
    };
    ci_steps::run(&at, leg, &mut out, &sha, &logs, &key, &masks);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_old_orphans_of_a_gone_process_are_swept() {
        let dead = {
            let mut c = std::process::Command::new("true").spawn().unwrap();
            c.wait().unwrap();
            c.id().to_string()
        };
        let me = std::process::id().to_string();
        let row = |run: &str, started: u64, pid: &str| format!("c1\t{run}\t{started}\t{pid}");
        let cut = 10_000;
        for pid in ["", "x", "0", "-1", dead.as_str()] {
            assert_eq!(orphan(&row("r1", 1, pid), "r9", cut), Some("c1"), "old, owner {pid:?} is not a live process");
        }
        assert_eq!(orphan(&row("r1", 1, &me), "r9", cut), None, "its lkc process still runs");
        assert_eq!(orphan(&row("r1", 1, "1"), "r9", cut), None, "EPERM (launchd/init) counts as alive");
        assert_eq!(orphan(&row("r1", cut, &dead), "r9", cut), None, "not over an hour old");
        assert_eq!(orphan(&row("r1", 1, ""), "r1", cut), None, "the current run's own");
        assert_eq!(orphan("c1\tr1", "r9", cut), None, "a row it can't read");
    }

    /// A command `feed` runs ends at the deadline, killed: how pulling and building an image count against the leg's.
    #[test]
    fn feed_kills_a_command_past_its_deadline() {
        let t = Instant::now();
        assert_eq!(feed(Command::new("sleep").arg("5"), b"", t + Duration::from_millis(200)), Err("timeout".to_string()));
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        assert_eq!(feed(&mut Command::new("cat"), b"in", t + Duration::from_secs(10)).as_deref(), Ok("in"));
        assert_eq!(feed(Command::new("sh").args(["-c", "echo no >&2; exit 1"]), b"", t + Duration::from_secs(10)), Err("no".to_string()));
    }

    #[test]
    fn leg_keys_are_plain_path_components() {
        assert_eq!(leg_key(".github/workflows/ci.yml", "test-ubuntu-latest-22", 0), "ci-test-ubuntu-latest-22-0");
        assert_eq!(leg_key(".github/workflows/ci.yml", "t-../../x y", 3), "ci-t-.._.._x_y-3");
        assert_eq!(leg_key("", "", 3), "--3");
        // two legs never share a container name, a log dir or a cleanup filter
        assert_ne!(leg_key(".github/workflows/ci.yml", "test", 0), leg_key(".github/workflows/ci.yaml", "test", 1), "ci.yml and ci.yaml");
        assert_ne!(leg_key("ci.yml", "t-a/b", 0), leg_key("ci.yml", "t-a_b", 1), "matrix values that sanitise alike");
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        // no global hooks: the dev machine's call the installed lkc
        let o = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// What `checkout` must not change in the source repo: its refs, objects, config and shallow file.
    fn source_state(src: &Path) -> String {
        let shallow = src.join(".git/shallow").exists();
        [git(src, &["for-each-ref"]), git(src, &["count-objects", "-v"]), git(src, &["config", "--local", "--list"]), format!("shallow={shallow}")].join("\n")
    }

    /// The workspace is a git repo as `actions/checkout` leaves it with `fetch-depth: 1`, here at a commit that is no
    /// branch's tip: shallow, the one commit, HEAD at it, the origin its GitHub URL, a clean status.
    #[test]
    fn checkout_leaves_a_shallow_clone_of_the_commit() {
        let base = std::env::temp_dir().join(format!("lkc-checkout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q"]);
        git(&src, &["remote", "add", "origin", "git@github.com:acme/app.git"]);
        for (f, text) in [("a.txt", "a\n"), ("dir/b.txt", "b\n"), ("c.txt", "c\n")] {
            std::fs::create_dir_all(src.join(f).parent().unwrap()).unwrap();
            std::fs::write(src.join(f), text).unwrap();
            git(&src, &["add", "."]);
            git(&src, &["commit", "-q", "-m", f]);
        }
        let sha = git(&src, &["rev-parse", "HEAD~1"]);
        let before = source_state(&src);
        let ws = base.join("ws");
        std::fs::create_dir(&ws).unwrap();
        checkout(&src, &sha, &ws).unwrap();
        assert_eq!(git(&ws, &["rev-parse", "HEAD"]), sha);
        assert_eq!(git(&ws, &["rev-parse", "--is-shallow-repository"]), "true");
        let types = git(&ws, &["cat-file", "--batch-all-objects", "--batch-check=%(objecttype)"]);
        assert_eq!(types.lines().filter(|t| *t == "commit").count(), 1, "exactly the one commit");
        assert_eq!(git(&ws, &["log", "-1", "--format=%H", "--", "dir/b.txt"]), sha);
        assert_eq!(git(&ws, &["remote", "get-url", "origin"]), "https://github.com/acme/app");
        assert_eq!(git(&ws, &["status", "--porcelain"]), "", "the index matches the files");
        assert!(!ws.join("c.txt").exists() && !ws.join(".git/objects/info/alternates").exists());
        // nothing of this host goes into the container: the source's path (FETCH_HEAD), the user's name (a reflog),
        // their git template (hooks)
        let leaked = Command::new("grep").arg("-rqF").arg(base.file_name().unwrap()).arg(ws.join(".git")).status().unwrap();
        assert_eq!(leaked.code(), Some(1), "the source path is in .git");
        assert!(!ws.join(".git/logs").exists() && !ws.join(".git/hooks").exists());
        assert_eq!(source_state(&src), before, "the source repo is untouched");
        git(&src, &["remote", "set-url", "origin", "/some/local/path"]);
        let ws2 = base.join("ws2");
        std::fs::create_dir(&ws2).unwrap();
        checkout(&src, &sha, &ws2).unwrap();
        assert_eq!(git(&ws2, &["remote"]), "", "no GitHub origin: none");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The `.git/config` a Docker leg streams has none of what `git init` writes on a Mac, so even an image without git
    /// gets a Linux runner's config; a native leg's checkout keeps it, as a macOS runner has it.
    #[test]
    fn a_docker_workspace_gets_a_linux_git_config() {
        let base = std::env::temp_dir().join(format!("lkc-linuxcfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (src, ws) = (base.join("src"), base.join("ws"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir(&ws).unwrap();
        git(&src, &["init", "-q"]);
        std::fs::write(src.join("a.txt"), "a\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "-m", "a"]);
        checkout(&src, &git(&src, &["rev-parse", "HEAD"]), &ws).unwrap();
        // the streamed file only: a dev machine's ~/.gitconfig may set either key
        let get = |k: &str| String::from_utf8(Command::new("git").arg("-C").arg(&ws).args(["config", "--local", "--get", k]).output().unwrap().stdout).unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(get("core.precomposeunicode"), "true\n", "the native workspace keeps the host's");
        }
        linux_config(&ws).unwrap();
        assert_eq!((get("core.ignorecase"), get("core.precomposeunicode")), (String::new(), String::new()));
        linux_config(&ws).unwrap(); // neither set, as after `git init` on a Linux host
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn secrets_are_masked_longest_first() {
        let s = json!({"A": "abc", "B": "abcdef", "C": "", "D": "l1\nline two\n  \n", "E": 7}).as_object().unwrap().clone();
        let m = masks(&s);
        assert_eq!(mask("abcdef abc l1 line two  x", &m), "*** *** *** ***  x");
        assert!(!m.iter().any(|v| v.trim().is_empty()), "an empty or blank value masks nothing");
    }
}
