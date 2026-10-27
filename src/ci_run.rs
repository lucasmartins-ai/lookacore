//! Runs one planned Linux leg of a workflow in a clean container: the commit streamed in with `git archive`, the
//! services in the container's network namespace, each `run:` step through `docker exec`. Logs, every secret masked,
//! go to `.looka/ci/<sha12>/<leg key>/<n>.log`. Every container a leg starts is removed when it ends.

use crate::expr;
use crate::safe;
use crate::workflow::{self, Leg, StepKind, Where};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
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

pub fn where_str(w: Where) -> &'static str {
    match w {
        Where::Docker => "docker",
        Where::Native => "native",
        Where::GithubOnly => "github-only",
        Where::NotRun => "not-run",
    }
}

/// `<workflow file stem>-<leg id>`, safe as a path component and in a container name (`Leg.id` is unique only within
/// one workflow and comes from repo-controlled matrix values): anything outside `[A-Za-z0-9._-]` becomes `_`, and a
/// key that is empty, `.` or `..` becomes `leg<idx>`.
pub fn leg_key(workflow: &str, id: &str, idx: usize) -> String {
    let stem = Path::new(workflow).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let key: String = format!("{stem}-{id}").chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect();
    if matches!(key.as_str(), "" | "." | "..") { format!("leg{idx}") } else { key }
}

/// Every non-empty secret value and each line of a multiline one, longest first, as GitHub registers them for masking.
fn masks(secrets: &Map<String, Value>) -> Vec<String> {
    let mut m: Vec<String> = secrets.values().filter_map(Value::as_str).flat_map(|s| std::iter::once(s).chain(s.lines())).filter(|s| !s.trim().is_empty()).map(str::to_string).collect();
    m.sort_by_key(|s| std::cmp::Reverse(s.len()));
    m.dedup();
    m
}

fn mask(s: &str, masks: &[String]) -> String {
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

fn docker(args: &[&str]) -> Result<String, String> {
    output(Command::new("docker").args(args))
}

/// `c` with `input` on its stdin; only for commands that read all of it before writing much.
fn feed(c: &mut Command, input: &[u8]) -> Result<String, String> {
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("{}: {e}", c.get_program().to_string_lossy()))?;
    let _ = child.stdin.take().map(|mut i| i.write_all(input)); // dropped here: EOF
    let o = child.wait_with_output().map_err(|e| e.to_string())?;
    if o.status.success() { Ok(String::from_utf8_lossy(&o.stdout).into_owned()) } else { Err(why(&o.stderr)) }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether process `pid` exists: `kill(pid, 0)` fails with ESRCH only when it doesn't (EPERM: it does, another
/// user's). A missing or odd pid is no owner (0 and negatives would name process groups).
// ponytail: a recycled pid keeps an orphan until that process exits; harmless, the next sweep gets it
fn alive(pid: &str) -> bool {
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

/// The lines of a `$GITHUB_ENV` or `$GITHUB_OUTPUT` file, as GitHub's runner reads them: `KEY=value`, or `KEY<<DELIM`,
/// the value's lines, then `DELIM`. `Err` is the runner's message for a malformed file, which fails the step.
fn file_cmds(text: &str) -> Result<Vec<(String, String)>, String> {
    let (mut out, mut lines) = (vec![], text.lines());
    while let Some(line) = lines.next() {
        let (eq, heredoc) = (line.find('='), line.find("<<"));
        if line.is_empty() {
            continue;
        } else if let Some(e) = eq.filter(|e| heredoc.is_none_or(|h| *e < h)) {
            if e == 0 {
                return Err(format!("Invalid format '{line}'. Name must not be empty"));
            }
            out.push((line[..e].to_string(), line[e + 1..].to_string()));
        } else if let Some(h) = heredoc {
            let (key, delim) = (&line[..h], &line[h + 2..]);
            if key.is_empty() || delim.is_empty() {
                return Err(format!("Invalid format '{line}'. Name must not be empty and delimiter must not be empty"));
            }
            let mut value = vec![];
            loop {
                match lines.next() {
                    Some(l) if l == delim => break,
                    Some(l) => value.push(l),
                    None => return Err(format!("Invalid value. Matching delimiter not found '{delim}'")),
                }
            }
            out.push((key.to_string(), value.join("\n")));
        } else {
            return Err(format!("Invalid format '{line}'"));
        }
    }
    Ok(out)
}

/// What steps hand to the ones after them: `$GITHUB_ENV` values and `$GITHUB_PATH` entries.
#[derive(Default)]
struct Carried {
    env: BTreeMap<String, String>,
    path: Vec<String>,
    base_path: String, // the image's PATH, read once the first entry arrives
}

impl Carried {
    /// A step's env: GitHub's defaults, the workflow's, job's and step's `env:`, then `$GITHUB_ENV`, which on GitHub
    /// overrides the job's env; `$GITHUB_PATH` entries go in front of PATH, the latest first.
    // ponytail: the planner merges step env into job env, so a step's own `env:` loses to `$GITHUB_ENV` here; split
    // `StepKind::Run.env` by level if that matters
    fn env_for(&self, sha: &str, n: usize, own: &Map<String, Value>) -> BTreeMap<String, String> {
        let defaults = [("CI", "true"), ("GITHUB_ACTIONS", "true"), ("GITHUB_WORKSPACE", "/work"), ("GITHUB_SHA", sha), ("GITHUB_REF", "refs/pull/0/merge"), ("GITHUB_EVENT_NAME", "pull_request"), ("RUNNER_OS", "Linux"), ("RUNNER_ARCH", "ARM64")];
        let mut e: BTreeMap<String, String> = defaults.map(|(k, v)| (k.to_string(), v.to_string())).into();
        e.extend(own.iter().map(|(k, v)| (k.clone(), expr::text(v))));
        e.extend(self.env.clone());
        if !self.path.is_empty() {
            e.insert("PATH".into(), self.path.iter().rev().chain([&self.base_path]).cloned().collect::<Vec<_>>().join(":"));
        }
        for (k, f) in [("GITHUB_ENV", "env"), ("GITHUB_PATH", "path"), ("GITHUB_OUTPUT", "output")] {
            e.insert(k.into(), format!("/tmp/gh/{f}{n}"));
        }
        e
    }

    /// Reads step `n`'s `$GITHUB_*` files back. Nothing here reads `steps.*.outputs`, but a malformed `$GITHUB_OUTPUT`
    /// still fails the step, as on GitHub.
    fn fold(&mut self, c: &str, n: usize) -> Result<(), String> {
        let cat = |f: &str| docker(&["exec", c, "cat", &format!("/tmp/gh/{f}{n}")]).unwrap_or_default(); // unwritten: no file
        let env = file_cmds(&cat("env")).map_err(|e| format!("GITHUB_ENV: {e}"))?;
        file_cmds(&cat("output")).map_err(|e| format!("GITHUB_OUTPUT: {e}"))?;
        let path: Vec<String> = cat("path").lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
        if !path.is_empty() && self.base_path.is_empty() {
            self.base_path = docker(&["exec", c, "printenv", "PATH"]).map_err(|e| format!("GITHUB_PATH: {e}"))?.trim().to_string();
        }
        self.env.extend(env);
        self.path.extend(path);
        Ok(())
    }
}

/// The leg as planned, nothing run: each step `not-run`, or `skipped` with the planner's reason.
fn planned(leg: &Leg, masks: &[String]) -> LegResult {
    let steps = leg
        .steps
        .iter()
        .map(|s| {
            let skip = match &s.kind {
                StepKind::Skip(r) => Some(mask(r, masks)),
                _ => None,
            };
            let status = if skip.is_some() { "skipped" } else { "not-run" };
            StepResult { name: mask(&s.name, masks), line: s.line, status: status.into(), exit_code: None, continue_on_error: s.continue_on_error, reason: skip, duration_ms: 0, log: None, warnings: s.warnings.clone() }
        })
        .collect();
    LegResult { workflow: leg.workflow.clone(), job: leg.job.clone(), job_line: leg.job_line, matrix: leg.matrix.clone(), at: where_str(leg.at).into(), image: leg.image.clone(), reason: leg.reason.clone(), steps }
}

/// The repo's top dir and the full sha of `rev`.
fn commit(root: &Path, rev: &str) -> Result<(PathBuf, String), String> {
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

/// The leg's image, pulled; or its `.looka/ci/<job>.Dockerfile` at the commit, built without a context and tagged
/// `lkc-ci/<repo>/<job>:<sha256 of the file, 12 chars>`.
fn image(leg: &Leg, top: &Path, sha: &str) -> Result<String, String> {
    let Some(df) = &leg.dockerfile else {
        let img = leg.image.as_deref().ok_or("needs-image")?;
        return docker(&["pull", "-q", img]).map(|_| img.to_string());
    };
    let text = workflow::git(top, &["show", &format!("{sha}:{df}")])?;
    let hash = feed(Command::new("shasum").args(["-a", "256"]), &text)?;
    let repo = top.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tag = format!("lkc-ci/{}/{}:{}", tag_part(&repo), tag_part(&leg.job), hash.get(..12).ok_or("shasum: no digest")?);
    feed(Command::new("docker").args(["build", "-q", "-t", &tag, "-"]), &text)?;
    Ok(tag)
}

/// `git archive <sha> | docker exec -i <c> tar -x -C /work`: the commit, never the working tree.
fn archive(top: &Path, sha: &str, c: &str) -> Result<(), String> {
    let mut git = Command::new("git").arg("-C").arg(top).args(["archive", sha]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("git: {e}"))?;
    let tar = Command::new("docker").args(["exec", "-i", c, "tar", "-x", "-C", "/work"]).stdin(git.stdout.take().ok_or("git archive: no stdout")?).output();
    let git = git.wait_with_output().map_err(|e| format!("git: {e}"))?;
    if !git.status.success() {
        return Err(format!("git archive: {}", why(&git.stderr)));
    }
    let tar = tar.map_err(|e| format!("docker: {e}"))?;
    if !tar.status.success() {
        return Err(format!("workspace: {}", why(&tar.stderr)));
    }
    Ok(())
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
/// then every one with a health check is waited for.
fn services(leg: &Leg, c: &str, labels: &[String], tmp: &Path) -> Result<(), String> {
    let net = format!("container:{c}");
    let mut started = vec![];
    for s in &leg.services {
        let env: BTreeMap<String, String> = s.env.iter().map(|(k, v)| (k.clone(), expr::text(v))).collect();
        let f = EnvFile::new(tmp, &env)?;
        let mut cmd = Command::new("docker");
        f.pass(cmd.args(["run", "-d", "--network", &net]).args(labels));
        if let Some(h) = &s.health {
            cmd.args(["--health-cmd", h, "--health-interval", "1s"]); // the planner keeps the command only
        }
        let id = output(cmd.arg(&s.image)).map_err(|e| format!("service {}: {e}", s.name))?;
        started.push((s, id.trim().to_string()));
    }
    for (s, id) in started.iter().filter(|(s, _)| s.health.is_some()) {
        healthy(id).map_err(|e| format!("service {}: {e}", s.name))?;
    }
    Ok(())
}

/// The job container (idle, the caches mounted), the commit in `/work`, then the services.
fn setup(top: &Path, sha: &str, leg: &Leg, out: &mut LegResult, c: &str, labels: &[String], tmp: &Path) -> Result<(), String> {
    let img = image(leg, top, sha).map_err(|e| format!("image: {e}"))?;
    out.image = Some(img.clone());
    let mut run = Command::new("docker");
    run.args(["run", "-d", "--name", c, "-w", "/work"]).args(labels);
    for v in CACHES {
        run.args(["-v", v]);
    }
    output(run.args([img.as_str(), "sleep", "infinity"]))?;
    docker(&["exec", c, "mkdir", "-p", "/tmp/gh"])?;
    archive(top, sha, c)?;
    services(leg, c, labels, tmp)
}

/// One `run:` step. The script goes to `/tmp/gh/step<n>` and the shell's command line is GitHub's, `{0}` being that
/// file, so neither the script nor its env shows up in `ps`. (exit code, stdout and stderr together, timed out)
fn exec(c: &str, n: usize, script: &str, shell: &str, wd: &str, env: &EnvFile, deadline: Instant) -> Result<(Option<i32>, Vec<u8>, bool), String> {
    let file = format!("/tmp/gh/step{n}");
    feed(Command::new("docker").args(["exec", "-i", c, "cp", "/dev/stdin", &file]), script.as_bytes())?;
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

/// Runs a planned `Docker` leg; any other leg comes back as planned, with nothing run. `idx` is the leg's index in the
/// plan (its key's fallback) and every non-empty value in `secrets` is masked as `***` in logs and in the result.
#[allow(dead_code)] // called by `lkc ci` (Task 7)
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
    let labels: Vec<String> = [format!("lkc.ci={run_id}"), format!("lkc.ci.leg={key}"), format!("lkc.ci.started={}", now_secs()), format!("lkc.ci.pid={}", std::process::id())].into_iter().flat_map(|l| ["--label".to_string(), l]).collect();
    let ready = commit(root, rev).and_then(|(top, sha)| {
        let logs = safe::looka_dir(root, &format!("ci/{}/{key}", &sha[..12]))?; // before any container: a refusal costs nothing
        setup(&top, &sha, leg, &mut out, &c, &labels, &tmp).map(|_| (sha, logs))
    });
    let (sha, logs) = match ready {
        Ok(x) => x,
        Err(e) => {
            out.at = where_str(Where::NotRun).into();
            out.reason = Some(mask(&e, &masks));
            return out;
        }
    };
    let (mut carried, mut stopped) = (Carried::default(), false);
    for (i, (step, r)) in leg.steps.iter().zip(out.steps.iter_mut()).enumerate() {
        let (StepKind::Run { script, shell, wd, env }, false) = (&step.kind, stopped) else {
            if step.kind == StepKind::Noop && !stopped {
                r.status = "passed".into();
            }
            continue;
        };
        let (n, t) = (i + 1, Instant::now());
        let wd = Path::new("/work").join(wd.as_deref().unwrap_or("")).display().to_string();
        let ran = EnvFile::new(&tmp, &carried.env_for(&sha, n, env)).and_then(|f| exec(&c, n, script, shell, &wd, &f, deadline));
        r.duration_ms = t.elapsed().as_millis() as u64;
        let mut timed_out = false;
        let ok = match ran {
            Err(e) => {
                r.reason = Some(mask(&e, &masks));
                false
            }
            Ok((code, bytes, timeout)) => {
                (r.exit_code, timed_out) = (code, timeout);
                match safe::write(&logs.join(format!("{n}.log")), mask(&String::from_utf8_lossy(&bytes), &masks).as_bytes()) {
                    Ok(()) => r.log = Some(format!(".looka/ci/{}/{key}/{n}.log", &sha[..12])),
                    Err(e) => r.reason = Some(e),
                }
                let folded = if timeout { Err("timeout".to_string()) } else { carried.fold(&c, n) };
                match folded {
                    Ok(()) => code == Some(0),
                    Err(e) => {
                        r.reason = Some(mask(&e, &masks));
                        false
                    }
                }
            }
        };
        r.status = if ok { "passed" } else { "failed" }.into();
        if timed_out {
            out.reason = Some("timeout".into());
        }
        stopped = timed_out || (!ok && !step.continue_on_error);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn file_commands_read_both_formats() {
        let got = file_cmds("A=1\n\nB<<EOF\nx=y\n\nz\nEOF\nC=a<<b\nD<<E=F\nv\nE=F\n").unwrap();
        let want = [("A", "1"), ("B", "x=y\n\nz"), ("C", "a<<b"), ("D", "v")];
        assert_eq!(got, want.map(|(k, v)| (k.to_string(), v.to_string())));
        assert_eq!(file_cmds("BAD\n").unwrap_err(), "Invalid format 'BAD'");
        assert_eq!(file_cmds("=x\n").unwrap_err(), "Invalid format '=x'. Name must not be empty");
        assert_eq!(file_cmds("K<<EOF\nnever closed\n").unwrap_err(), "Invalid value. Matching delimiter not found 'EOF'");
        assert_eq!(file_cmds("").unwrap(), vec![]);
    }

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

    #[test]
    fn leg_keys_are_plain_path_components() {
        assert_eq!(leg_key(".github/workflows/ci.yml", "test-ubuntu-latest-22", 0), "ci-test-ubuntu-latest-22");
        assert_eq!(leg_key(".github/workflows/ci.yml", "t-../../x y", 3), "ci-t-.._.._x_y");
        assert_eq!(leg_key("", "", 3), "-");
    }

    #[test]
    fn secrets_are_masked_longest_first() {
        let s = json!({"A": "abc", "B": "abcdef", "C": "", "D": "l1\nline two\n  \n", "E": 7}).as_object().unwrap().clone();
        let m = masks(&s);
        assert_eq!(mask("abcdef abc l1 line two  x", &m), "*** *** *** ***  x");
        assert!(!m.iter().any(|v| v.trim().is_empty()), "an empty or blank value masks nothing");
    }
}
