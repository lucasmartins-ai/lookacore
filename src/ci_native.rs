//! `lkc ci`: every leg of the repo's pull_request workflows at a rev, Linux ones in Docker (`ci_run`), macOS ones on
//! this host in a temp dir, at most 2 at a time in `needs:` order; then one verdict as an exit code.

use crate::ci_engine;
use crate::ci_run::{self, LegResult, StepResult};
use crate::ci_steps::{self, Host};
use crate::expr;
use crate::safe;
use crate::workflow::{self, Leg, StepKind, Where};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub rev: String,
    pub duration_ms: u64,
    pub legs: Vec<LegResult>,
    /// why nothing ran: Docker down, the secrets or vars file, no pull_request workflow, a bad rev
    pub error: Option<String>,
    /// what no leg carries, for stderr in human mode: a job dropped by an `if:` that read empty vars
    #[serde(skip)]
    pub notes: Vec<String>,
}

/// The host env a native step keeps. The rest of lkc's env (tokens among it) stays out, as on a fresh runner.
const KEEP: [&str; 9] = ["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE"];

/// `c` with only the `KEEP` part of lkc's env, as every native step gets it.
fn kept(c: &mut Command) -> &mut Command {
    c.env_clear().envs(KEEP.iter().filter_map(|k| std::env::var_os(k).map(|v| (k, v))))
}

fn kill_group(pgid: u32) {
    // SAFETY: plain kill(2) on a process group this leg created and still leads (its leader is unreaped)
    unsafe { libc::kill(-(pgid as i32), libc::SIGKILL) };
}

/// The process groups of the native legs running now, 0 a free slot: at most 2 legs run at once.
static LEADERS: [AtomicI32; 2] = [AtomicI32::new(0), AtomicI32::new(0)];

/// SIGINT, SIGTERM, SIGHUP: kill what the native legs run, which sits in process groups of its own that a terminal's
/// Ctrl-C doesn't reach, then die of the signal as lkc would without this. Async-signal-safe calls only.
extern "C" fn on_signal(sig: libc::c_int) {
    for l in &LEADERS {
        let pgid = l.load(Ordering::SeqCst);
        if pgid > 0 {
            // SAFETY: kill(2) is async-signal-safe
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
    // SAFETY: sigaction(2) and raise(3) are async-signal-safe; zeroed is SIG_DFL with an empty mask. The signal is
    // blocked while this runs, so it is delivered, to the default action, once this returns.
    unsafe {
        let dfl: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, &dfl, std::ptr::null_mut());
        libc::raise(sig);
    }
}

fn on_signals() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: installs `on_signal`, which makes async-signal-safe calls only
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// Removes what runs killed before their cleanup left in `$TMPDIR`: a leg's temp dir (its scripts, secrets substituted
/// in, and their unmasked output), a container's env file and checkout. That is every `lkc-ci-<pid>-…` whose lkc
/// process `pid` is gone.
fn sweep_tmp() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some((pid, _)) = name.strip_prefix("lkc-ci-").and_then(|r| r.split_once('-')) else { continue };
        if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && !ci_run::alive(pid) {
            let _ = if e.file_type().is_ok_and(|t| t.is_dir()) { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
        }
    }
}

/// A leg's temp dir: `work/` the workspace, `gh/` the step scripts, their output and the `$GITHUB_*` files, `temp/` the
/// `$RUNNER_TEMP`. Every step joins the process group of `leader`, an idle `cat` this leg owns, so what a step leaves
/// running (`npm start &`) lives on into the next steps, as on a runner, and is killed with the group when the leg ends.
/// Dropping it removes the dir.
// ponytail: a step that calls setsid leaves the group: at the deadline it is killed itself, but what it started
// outlives the leg; GitHub's runner kills by process tree, add that if it bites
struct TempDir {
    dir: PathBuf,
    ws: String,
    gh: String,
    temp: String,
    arch: &'static str,
    deadline: Instant,
    leader: Child,
}

impl TempDir {
    fn new(dir: PathBuf, deadline: Instant) -> Result<TempDir, String> {
        // create, not create_all: a dir that is already there is not ours
        std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let leader = match Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).process_group(0).spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_dir(&dir);
                return Err(format!("cat: {e}"));
            }
        };
        let pgid = leader.id() as i32;
        // ponytail: no free slot (can't happen, 2 legs at most) leaves this leg to the leg's own cleanup only
        let _ = LEADERS.iter().any(|l| l.compare_exchange(0, pgid, Ordering::SeqCst, Ordering::SeqCst).is_ok());
        let path = |d: &str| dir.join(d).display().to_string();
        let arch = if std::env::consts::ARCH == "x86_64" { "X64" } else { "ARM64" };
        let t = TempDir { ws: path("work"), gh: path("gh"), temp: path("temp"), dir, arch, deadline, leader };
        for d in [&t.ws, &t.gh, &t.temp] {
            std::fs::create_dir(d).map_err(|e| format!("{d}: {e}"))?;
        }
        Ok(t)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let pgid = self.leader.id();
        kill_group(pgid);
        for l in &LEADERS {
            let _ = l.compare_exchange(pgid as i32, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
        let _ = self.leader.wait(); // only now can its pgid go to another process
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Host for TempDir {
    fn runner(&self) -> [&str; 5] {
        [&self.ws, "macOS", self.arch, &self.gh, &self.temp]
    }

    /// The script goes to a 0600 file and the shell's command line is GitHub's with `{0}` that file, so the script,
    /// secrets substituted into it, never shows up in `ps`. Output goes to a file too: a background process that
    /// holds it open can't hang the step.
    fn deadline(&self) -> Instant {
        self.deadline
    }

    fn exec(&self, n: usize, script: &str, shell: &str, wd: &str, env: &BTreeMap<String, String>, until: Instant) -> Result<(Option<i32>, Vec<u8>, bool), String> {
        let (file, out) = (format!("{}/step{n}", self.gh), format!("{}/out{n}", self.gh));
        let create = |p: &str| std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(p).map_err(|e| format!("{p}: {e}"));
        create(&file)?.write_all(script.as_bytes()).map_err(|e| format!("{file}: {e}"))?;
        let log = create(&out)?;
        // ponytail: split on whitespace, so a template with a quoted argument (`pwsh -command ". '{0}'"`) breaks
        let mut argv = shell.split_whitespace().map(|a| a.replace("{0}", &file));
        let prog = argv.next().ok_or("empty shell")?;
        let mut cmd = Command::new(&prog);
        // as on a runner, no user git config or gh login: `~/.gitconfig`'s credential helper would push as the user, and
        // its global hooks fire on a step's commit or push (LookATester's runs `lkc ci` again). The global config is the
        // leg's own file, which git creates when a step writes it (`git config --global user.name bot`). The workflow
        // may set any of these.
        let (git_config, gh_config) = (self.dir.join("gitconfig"), self.dir.join("gh-config"));
        let runner = [("GIT_CONFIG_GLOBAL", git_config.as_os_str()), ("GIT_CONFIG_NOSYSTEM", "1".as_ref()), ("GIT_TERMINAL_PROMPT", "0".as_ref()), ("GH_CONFIG_DIR", gh_config.as_os_str())];
        kept(&mut cmd).args(argv).current_dir(wd).envs(runner).envs(env).stdin(Stdio::null());
        cmd.stdout(log.try_clone().map_err(|e| format!("{out}: {e}"))?).stderr(log).process_group(self.leader.id() as i32);
        let mut child = cmd.spawn().map_err(|e| format!("{prog} in {wd}: {e}"))?;
        // ponytail: polls every 10 ms; holding the child unreaped is what makes the kill below safe from pid reuse
        let (status, timed_out) = loop {
            match child.try_wait() {
                Ok(None) if Instant::now() >= until => {
                    // ponytail: past the step's own timeout only its shell is killed, so the leg can go on (continue-on-error);
                    // what it started lives on in the group until the leg ends. A runner kills the step's process tree.
                    if until >= self.deadline {
                        kill_group(self.leader.id()); // the leg ends here: its leader goes too
                    }
                    let _ = child.kill(); // and a step that left the group (setsid), or this would wait for it
                    break (child.wait(), true);
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Ok(Some(s)) => break (Ok(s), false),
                Err(e) => break (Err(e), false),
            }
        };
        let code = status.map_err(|e| format!("{prog}: {e}"))?.code();
        Ok((code.filter(|_| !timed_out), std::fs::read(&out).unwrap_or_default(), timed_out))
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(path).unwrap_or_default() // unwritten: no file
    }

    fn base_path(&self) -> Result<String, String> {
        std::env::var("PATH").map_err(|e| format!("PATH: {e}"))
    }
}

fn not_run(mut out: LegResult, why: String) -> LegResult {
    out.at = ci_run::where_str(Where::NotRun).into();
    out.reason = Some(why);
    out
}

/// The leg with its temp workspace `ws` in place of `workflow::NATIVE_WS`; a `Late` step gets it once it is planned.
fn in_workspace(leg: &Leg, ws: &str) -> Leg {
    let mut leg = leg.clone();
    leg.steps.iter_mut().for_each(|s| workflow::in_workspace(&mut s.kind, ws));
    leg
}

/// `18`, `v18.2`, `3.11.x` as [18], [18, 2], [3, 11]; `None` for a range or a name (`>=1.21`, `lts/*`, `stable`).
fn numeric(v: &str) -> Option<Vec<u64>> {
    let v = v.trim().trim_start_matches('v');
    let v = v.strip_suffix(".x").or_else(|| v.strip_suffix(".*")).unwrap_or(v);
    v.split('.').map(|p| p.parse().ok()).collect()
}

/// Why this host can't stand in for a setup step that pins `tool` at `wanted`: its own toolchain differs (major or
/// major.minor, as far as `wanted` goes), or one of the two versions can't be told. `None`: it can. A Rust toolchain
/// action pinning a channel (`stable`) takes any host toolchain. `version` is the host's `--version` output.
fn mismatch(tool: &str, wanted: Option<&str>, version: &str) -> Option<String> {
    let want = wanted.and_then(numeric);
    if tool == "rust" && wanted.is_some() && want.is_none() {
        return None;
    }
    let found = regex::Regex::new(r"\d+(\.\d+)+").unwrap().find(version).map(|m| m.as_str());
    match (want, found.and_then(numeric)) {
        (Some(w), Some(f)) if f.starts_with(&w) => None,
        (Some(_), Some(_)) => Some(format!("host {tool} {} != {}", found.unwrap_or(""), wanted.unwrap_or(""))),
        _ => Some(format!("host {tool} version unknown")),
    }
}

/// Each setup step that pins a toolchain this host lacks becomes `Skip`, with the reason. Returns how many steps to
/// run: none after the first such, which would run on the wrong toolchain and fail through no fault of the change.
fn check_toolchains(leg: &mut Leg, ws: &str) -> usize {
    for (i, s) in leg.steps.iter_mut().enumerate() {
        let (StepKind::Noop | StepKind::Late(_), Some((tool, wanted))) = (&s.kind, &s.setup) else { continue };
        let argv: &[&str] = match tool.as_str() {
            "node" => &["node", "--version"],
            "python" => &["python3", "--version"],
            "go" => &["go", "version"],
            "rust" => &["rustc", "--version"],
            _ => &[], // java, dotnet, …: no version lkc reads, so nothing to compare
        };
        let out = argv.first().map(|p| kept(&mut Command::new(p)).args(&argv[1..]).current_dir(ws).stdin(Stdio::null()).output());
        let version = out.and_then(Result::ok).filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned());
        if let Some(why) = mismatch(tool, wanted.as_deref(), version.as_deref().unwrap_or("")) {
            s.kind = StepKind::Skip(why);
            return i + 1;
        }
    }
    leg.steps.len()
}

/// Runs a planned `Native` leg on this host, in a temp dir the commit is checked out into (`ci_run::checkout`); any other
/// leg comes back as planned. Same `idx` and `secrets` as `run_docker`, which it mirrors.
pub fn run_native(root: &Path, rev: &str, run_id: &str, idx: usize, leg: &Leg, secrets: &Map<String, Value>) -> LegResult {
    let deadline = Instant::now() + Duration::from_secs(leg.timeout_min.min(360) * 60);
    let masks = ci_run::masks(secrets);
    let out = ci_run::planned(leg, &masks);
    if leg.at != Where::Native {
        return out;
    } else if !leg.services.is_empty() {
        return not_run(out, "services need Linux".into()); // GitHub runs service containers on Linux runners only
    } else if !cfg!(target_os = "macos") {
        return not_run(out, "macOS legs need a macOS host".into());
    }
    let key = ci_run::leg_key(&leg.workflow, &leg.id, idx);
    let ready = ci_run::commit(root, rev).and_then(|(top, sha)| {
        let logs = safe::looka_dir(root, &format!("ci/{}/{key}", &sha[..12]))?;
        let host = TempDir::new(std::env::temp_dir().join(format!("lkc-ci-{run_id}-{key}")), deadline)?;
        ci_run::checkout(&top, &sha, Path::new(&host.ws))?;
        Ok((sha, logs, host))
    });
    let (sha, logs, host) = match ready {
        Ok(x) => x,
        Err(e) => return not_run(out, ci_run::mask(&e, &masks)),
    };
    let mut leg = in_workspace(leg, &host.ws);
    let runs = check_toolchains(&mut leg, &host.ws);
    let mut out = ci_run::planned(&leg, &masks);
    leg.steps.truncate(runs); // the rest stay not-run
    ci_steps::run(&host, &leg, &mut out, &sha, &logs, &key, &masks);
    out
}

/// `KEY=value` lines of `~/.config/lkc/<dir>/<owner>/<name>.env`, `<owner>/<name>` from the origin remote; blank lines
/// and `#` comments skipped. No remote or no file: none. A `private` file anyone but its owner can read is refused.
fn env_file(root: &Path, dir: &str, private: bool) -> Result<Map<String, Value>, String> {
    let slug = workflow::git_line(root, &["config", "--get", "remote.origin.url"]).map(|u| workflow::repo_slug(&u)).unwrap_or_default();
    let (Some((owner, name)), Some(home)) = (slug.split_once('/'), std::env::var_os("HOME")) else { return Ok(Map::new()) };
    if [owner, name].iter().any(|p| matches!(*p, "." | "..")) {
        return Ok(Map::new());
    }
    let path = Path::new(&home).join(".config/lkc").join(dir).join(owner).join(format!("{name}.env"));
    let mode = match std::fs::metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(m) => m.permissions().mode() & 0o777,
    };
    if private && mode != 0o600 {
        return Err(format!("secrets file must be mode 0600: {}", path.display()));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let lines = text.lines().map(str::trim_start).filter(|l| !l.is_empty() && !l.starts_with('#'));
    Ok(lines.filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_string(), Value::from(v))).collect())
}

/// `private` (a bool) and `visibility` (public, private or internal) of a `gh api repos/<owner>/<name>` answer, both or
/// none.
fn facts(json: &str) -> Option<Map<String, Value>> {
    let v: Value = serde_json::from_str(json.trim()).ok()?;
    let (private, visibility) = (v["private"].as_bool()?, v["visibility"].as_str()?);
    matches!(visibility, "public" | "private" | "internal").then(|| [("private", Value::from(private)), ("visibility", visibility.into())].into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// What GitHub's API says of the origin repository that git doesn't: `private` and `visibility`, for
/// `github.event.repository`. From `gh api` when gh is on PATH and answers within 10 s, then cached in
/// `~/.config/lkc/ci-repo/<owner>/<name>.json` (its dirs 0700; the file holds nothing secret); else from that cache, for
/// offline runs. Neither: none, so unknown. Under `ci-repo`, only real dirs and a regular file are used: no symlink,
/// and no FIFO, which would hang the read or the write.
fn repo_facts(root: &Path) -> Map<String, Value> {
    let slug = workflow::git_line(root, &["config", "--get", "remote.origin.url"]).map(|u| workflow::repo_slug(&u)).unwrap_or_default();
    let plain = |p: &str| !p.is_empty() && !matches!(p, "." | "..") && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let (Some((owner, name)), Some(home)) = (slug.split_once('/').filter(|(o, n)| plain(o) && plain(n)), std::env::var_os("HOME")) else { return Map::new() };
    let dirs = [Path::new(&home).join(".config/lkc/ci-repo"), Path::new(&home).join(".config/lkc/ci-repo").join(owner)];
    let file = dirs[1].join(format!("{name}.json"));
    let is_dir = |d: &PathBuf| std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()); // a symlink is not
    let cached = || {
        // O_NONBLOCK: opening a FIFO waits for a writer otherwise
        use std::io::Read;
        let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&file).ok()?;
        if !f.metadata().ok()?.is_file() {
            return None;
        }
        let mut text = String::new();
        f.take(4096).read_to_string(&mut text).ok()?; // two fields: anything longer is not lkc's
        facts(&text)
    };
    // gh first, so a cache that went stale only matters offline; 10 s at most, as a push waits on it
    let gh = ci_run::feed(Command::new("gh").args(["api", &format!("repos/{owner}/{name}"), "--jq", "{private: .private, visibility: .visibility}"]), b"", Instant::now() + Duration::from_secs(10));
    let Some(f) = gh.ok().and_then(|out| facts(&out)) else { return dirs.iter().all(is_dir).then(cached).flatten().unwrap_or_default() };
    let made = |d: &PathBuf| is_dir(d) || (std::fs::symlink_metadata(d).is_err() && std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).is_ok());
    let file_ok = std::fs::symlink_metadata(&file).map_or(true, |m| m.is_file()); // opening a FIFO to write waits too
    if dirs.iter().all(made) && file_ok {
        let _ = safe::write(&file, Value::Object(f.clone()).to_string().as_bytes()); // refuses a symlink at the file
    }
    f
}

/// `secrets.*`: `~/.config/lkc/ci-secrets/<owner>/<name>.env`, mode 0600.
pub fn secrets(root: &Path) -> Result<Map<String, Value>, String> {
    env_file(root, "ci-secrets", true)
}

/// `vars.*`: `~/.config/lkc/ci-vars/<owner>/<name>.env`, any mode. Not secrets: GitHub doesn't mask them either.
pub fn vars(root: &Path) -> Result<Map<String, Value>, String> {
    env_file(root, "ci-vars", false)
}

fn local(l: &LegResult) -> bool {
    matches!(l.at.as_str(), "docker" | "native")
}

/// A step that fails the leg: it failed and the leg did not continue past it, or it timed out, which GitHub fails
/// whatever continue-on-error says. The exit code, the render and the jobs that need the leg all go by it.
fn hard(s: &StepResult) -> bool {
    s.status == "failed" && (!s.continue_on_error || s.timed_out)
}

/// A step of the leg failed it (`hard`).
fn failed(l: &LegResult) -> bool {
    l.steps.iter().any(hard)
}

/// Why a leg can't start: a job it `needs` failed, or has no leg that passed here (not run, github-only, or not planned:
/// a job GitHub skips takes the jobs that need it along, in the planner, so this is a `needs:` the workflow lacks).
/// `deps` are the legs of those jobs, all done.
fn blocked(leg: &Leg, deps: &[usize], legs: &[Leg], done: &[Option<LegResult>]) -> Option<String> {
    leg.needs.iter().find_map(|job| {
        let theirs: Vec<&LegResult> = deps.iter().filter(|&&j| legs[j].job == *job).filter_map(|&j| done[j].as_ref()).collect();
        if theirs.iter().any(|r| failed(r)) {
            Some(format!("needs: {job} failed"))
        } else if !theirs.iter().any(|r| local(r)) {
            Some(format!("needs: {job} did not run locally"))
        } else {
            None
        }
    })
}

/// Runs the legs, at most 2 at a time; a leg starts once every leg of the jobs it needs, in its workflow, is done.
fn schedule(root: &Path, sha: &str, legs: &[Leg], secrets: &Map<String, Value>) -> Vec<LegResult> {
    let masks = ci_run::masks(secrets);
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let run_id = &format!("{}-{millis}", std::process::id()); // `sweep_tmp` reads the pid back from temp names
    let deps = |i: usize| -> Vec<usize> { (0..legs.len()).filter(|&j| legs[j].workflow == legs[i].workflow && legs[i].needs.contains(&legs[j].job)).collect() };
    let mut done: Vec<Option<LegResult>> = vec![None; legs.len()];
    std::thread::scope(|s| {
        let (mut pending, mut running): (Vec<usize>, Vec<(usize, std::thread::ScopedJoinHandle<LegResult>)>) = ((0..legs.len()).collect(), vec![]);
        loop {
            while running.len() < 2 {
                let ready = pending.iter().position(|&i| deps(i).iter().all(|&j| done[j].is_some()));
                // nothing ready and nothing running: a `needs:` cycle; its first leg goes on, its needs unmet
                let Some(p) = ready.or((running.is_empty() && !pending.is_empty()).then_some(0)) else { break };
                let i = pending.remove(p);
                let leg = &legs[i];
                let here = matches!(leg.at, Where::Docker | Where::Native);
                match blocked(leg, &deps(i), legs, &done).filter(|_| here) {
                    Some(why) => done[i] = Some(not_run(ci_run::planned(leg, &masks), why)),
                    None if !here => done[i] = Some(ci_run::planned(leg, &masks)),
                    None if leg.at == Where::Docker => running.push((i, s.spawn(move || ci_run::run_docker(root, sha, run_id, i, leg, secrets)))),
                    None => running.push((i, s.spawn(move || run_native(root, sha, run_id, i, leg, secrets)))),
                }
            }
            if running.is_empty() {
                break;
            }
            // ponytail: polls every 100 ms; a channel would hang for good if a runner panicked
            let p = loop {
                match running.iter().position(|(_, h)| h.is_finished()) {
                    Some(p) => break p,
                    None => std::thread::sleep(Duration::from_millis(100)),
                }
            };
            let (i, h) = running.swap_remove(p);
            done[i] = Some(h.join().unwrap_or_else(|_| not_run(ci_run::planned(&legs[i], &masks), "lkc: the runner panicked".into())));
        }
    });
    done.into_iter().flatten().collect()
}

fn legs(root: &Path, rev: &str, engine: &ci_engine::Settings, report: &mut Report) -> Result<Vec<LegResult>, String> {
    let (_, sha) = ci_run::commit(root, rev)?;
    report.rev = sha.clone();
    let secrets = secrets(root)?;
    let legs = workflow::plan(root, &sha, &secrets, &vars(root)?, || repo_facts(root), &mut report.notes)?;
    if legs.is_empty() {
        return Err("no workflow runs on pull_request".into());
    }
    // held until the legs are done; native and github-only runs never touch an engine
    let _engine = legs.iter().any(|l| l.at == Where::Docker).then(|| ci_engine::Hold::engine(engine)).transpose()?;
    Ok(schedule(root, &sha, &legs, &secrets))
}

/// 1 when a step failed (other than 127, command not found) and its leg did not continue, or a step timed out; else 2
/// (not verified) when nothing ran, a leg or step is not-run or skipped, or a step's command was not found; else 0. A
/// step not run after a failure with an exit code (not 127) is one GitHub skips too: it counts for nothing. Legs left
/// to GitHub count for nothing either way.
fn verdict(r: &Report) -> i32 {
    let steps = || r.legs.iter().flat_map(|l| &l.steps);
    let hard: Vec<_> = steps().filter(|s| hard(s)).collect();
    let unverified = |l: &LegResult| l.steps.iter().enumerate().any(|(i, s)| s.status == "skipped" || (s.status == "not-run" && !ci_steps::after_failure(&l.steps[..i])));
    if r.error.is_some() {
        2
    } else if hard.iter().any(|s| s.exit_code != Some(127)) {
        1
    } else if !hard.is_empty() || r.legs.iter().any(|l| l.at == "not-run") || r.legs.iter().any(unverified) || !r.legs.iter().any(local) {
        2
    } else {
        0
    }
}

/// Every leg at `rev`, its Docker legs on the engine `engine` resolves, and the verdict as an exit code.
pub fn run_all(root: &Path, rev: &str, engine: &ci_engine::Settings) -> (i32, Report) {
    let t = Instant::now();
    on_signals();
    sweep_tmp();
    let mut r = Report { rev: rev.to_string(), duration_ms: 0, legs: vec![], error: None, notes: vec![] };
    match legs(root, rev, engine, &mut r) {
        Ok(legs) => r.legs = legs,
        Err(e) => r.error = Some(e),
    }
    r.duration_ms = t.elapsed().as_millis() as u64;
    (verdict(&r), r)
}

/// One line per leg and one per failed step, every secret masked.
pub fn render(root: &Path, r: &Report) -> String {
    let masks = secrets(root).map(|s| ci_run::masks(&s)).unwrap_or_default();
    let mut out = r.error.as_ref().map(|e| format!("lkc ci: NOT VERIFIED: {e}\n")).unwrap_or_default();
    for l in &r.legs {
        let matrix: Vec<String> = l.matrix.iter().map(|(k, v)| format!("{k}={}", expr::text(v))).collect();
        let matrix = if matrix.is_empty() { String::new() } else { format!(" ({})", matrix.join(", ")) };
        let skipped = l.steps.iter().filter(|s| s.status == "skipped").count();
        let state = match (local(l), &l.reason) {
            (true, _) => [if failed(l) { "failed".to_string() } else { "passed".to_string() }, if skipped > 0 { format!(", {skipped} step(s) skipped") } else { String::new() }, l.reason.as_ref().map(|r| format!(" ({r})")).unwrap_or_default()].concat(),
            (false, Some(why)) => why.clone(),
            (false, None) => "runs on GitHub only".into(),
        };
        out += &format!("{:<11} {}:{} {}{matrix}: {state}\n", l.at, l.workflow, l.job_line, l.job);
        for s in l.steps.iter().filter(|s| s.status == "failed") {
            let code = s.exit_code.map_or("no exit code".to_string(), |c| format!("exit {c}"));
            let coe = if s.continue_on_error { " (continue-on-error)" } else { "" };
            let why = s.reason.as_ref().map(|r| format!(": {r}")).unwrap_or_default();
            let log = s.log.as_ref().map(|p| format!(", log {p}")).unwrap_or_default();
            out += &format!("  failed {}:{} {}: {code}{coe}{why}{log}\n", l.workflow, s.line, s.name);
        }
    }
    ci_run::mask(&out, &masks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci_run::StepResult;

    fn leg(at: &str, steps: &[(&str, Option<i32>, bool)]) -> LegResult {
        let steps = steps.iter().map(|&(status, exit_code, continue_on_error)| StepResult { name: "s".into(), line: 1, status: status.into(), exit_code, continue_on_error, reason: None, duration_ms: 0, log: None, warnings: vec![], timed_out: false }).collect();
        LegResult { workflow: "w".into(), job: "j".into(), job_line: 1, matrix: Map::new(), at: at.into(), image: None, reason: None, steps }
    }

    #[test]
    fn host_toolchains_match_by_version_component() {
        assert_eq!(mismatch("node", Some("22"), "v22.22.3\n"), None);
        assert_eq!(mismatch("python", Some("3.12"), "Python 3.12.1"), None);
        assert_eq!(mismatch("python", Some("3.1"), "Python 3.12.1").as_deref(), Some("host python 3.12.1 != 3.1"), "3.1 is not a prefix of 3.12");
        assert_eq!(mismatch("go", Some("1.22.x"), "go version go1.22.3 darwin/arm64"), None);
        assert_eq!(mismatch("node", Some("18"), "v22.1.0").as_deref(), Some("host node 22.1.0 != 18"));
        assert_eq!(mismatch("node", Some("lts/*"), "v22.1.0").as_deref(), Some("host node version unknown"));
        assert_eq!(mismatch("node", None, "v22.1.0").as_deref(), Some("host node version unknown"), "a version lkc can't read");
        assert_eq!(mismatch("node", Some("22"), "").as_deref(), Some("host node version unknown"), "no node on the host");
        assert_eq!(mismatch("rust", Some("stable"), ""), None, "a channel: any host toolchain");
        assert_eq!(mismatch("rust", Some("1.80"), "rustc 1.97.1 (8bab26f4f 2026-07-14)").as_deref(), Some("host rust 1.97.1 != 1.80"));
    }

    /// Only a `private` bool and a known `visibility` are taken from gh's answer (or the cache), and nothing else.
    #[test]
    fn repo_facts_are_a_private_bool_and_a_visibility() {
        assert_eq!(facts("{\"private\":true,\"visibility\":\"internal\",\"x\":1}\n").map(Value::Object), Some(serde_json::json!({"private": true, "visibility": "internal"})));
        for bad in ["", "null", "{\"private\":\"true\",\"visibility\":\"private\"}", "{\"private\":false}", "{\"private\":false,\"visibility\":\"secret\"}"] {
            assert_eq!(facts(bad), None, "{bad}");
        }
    }

    /// A setup action lkc can't check on this host (java, dotnet, ruby, …) is skipped, and nothing after it runs: the
    /// host's own toolchain, if any, would stand in for the pinned one unseen.
    #[test]
    fn an_unknown_setup_action_on_a_native_leg_is_skipped() {
        let src = "on: pull_request\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - uses: actions/setup-java@v4\n        with:\n          java-version: 21\n      - run: java -version\n";
        let mut leg = workflow::legs(".github/workflows/ci.yml", src, &[], &workflow::pr_ctx("abc", "acme/app", "f", "main", "", Map::new())).remove(0);
        assert_eq!(check_toolchains(&mut leg, "."), 1, "the steps after it are not run");
        assert_eq!(leg.steps[0].kind, StepKind::Skip("host java version unknown".into()));
    }

    /// A step that leaves the leg's process group (setsid) is still stopped at the deadline, not waited for.
    #[test]
    fn a_step_that_leaves_the_process_group_still_ends_at_the_deadline() {
        let dir = std::env::temp_dir().join(format!("lkc-ci-{}-setsid", std::process::id()));
        let host = TempDir::new(dir, Instant::now() + Duration::from_secs(1)).unwrap();
        let t = Instant::now();
        // perl: macOS has no setsid(1)
        let (code, _, timed_out) = host.exec(1, "exec perl -MPOSIX -e 'POSIX::setsid(); sleep 20'", "bash -e {0}", &host.ws, &BTreeMap::new(), host.deadline).unwrap();
        assert!(timed_out && code.is_none(), "{code:?} {timed_out}");
        assert!(t.elapsed() < Duration::from_secs(10), "waited for the step past the deadline: {:?}", t.elapsed());
    }

    #[test]
    fn verdict_follows_the_exit_code_rule() {
        let v = |legs: Vec<LegResult>| verdict(&Report { rev: "x".into(), duration_ms: 0, legs, error: None, notes: vec![] });
        let ok = || leg("native", &[("passed", Some(0), false)]);
        assert_eq!(v(vec![ok(), leg("github-only", &[])]), 0, "github-only legs alone don't make it 2");
        assert_eq!(v(vec![leg("docker", &[("failed", Some(3), true), ("passed", Some(0), false)])]), 0, "continue-on-error");
        assert_eq!(v(vec![leg("docker", &[("failed", Some(1), false), ("not-run", None, false)]), leg("not-run", &[])]), 1);
        assert_eq!(v(vec![leg("docker", &[("failed", None, false)])]), 1, "a timeout or a malformed $GITHUB_ENV fails");
        assert_eq!(v(vec![leg("docker", &[("failed", Some(127), false)])]), 2, "command not found: not verified");
        assert_eq!(v(vec![ok(), leg("docker", &[("skipped", None, false)])]), 2);
        assert_eq!(v(vec![ok(), leg("not-run", &[])]), 2);
        assert_eq!(v(vec![leg("github-only", &[])]), 2, "nothing ran here");
        assert_eq!(verdict(&Report { rev: "x".into(), duration_ms: 0, legs: vec![], error: Some("docker is not running".into()), notes: vec![] }), 2);
    }

    /// A step a failure stopped the leg before is one GitHub doesn't run either: a job-level continue-on-error failure
    /// with steps after it is green there, and here. Not after a timeout or a command not found (no exit code or 127),
    /// and a skipped step after the stop is still unverified (an `if: always()` one runs on GitHub).
    #[test]
    fn the_steps_after_a_failure_github_skips_too() {
        let v = |legs: Vec<LegResult>| verdict(&Report { rev: "x".into(), duration_ms: 0, legs, error: None, notes: vec![] });
        assert_eq!(v(vec![leg("native", &[("passed", Some(0), false), ("failed", Some(3), true), ("not-run", None, true), ("not-run", None, true)])]), 0);
        assert_eq!(v(vec![leg("native", &[("failed", Some(127), true), ("not-run", None, true)])]), 2, "command not found");
        assert_eq!(v(vec![leg("native", &[("failed", None, true), ("not-run", None, true)])]), 2, "no exit code");
        assert_eq!(v(vec![leg("native", &[("failed", Some(3), true), ("skipped", None, true)])]), 2, "skipped, not run past the stop");
        assert_eq!(v(vec![leg("native", &[("failed", Some(1), true), ("passed", Some(0), false), ("failed", Some(127), true), ("not-run", None, true)])]), 2, "the failure that stopped it is the last one");
        assert_eq!(v(vec![leg("native", &[("passed", Some(0), false), ("not-run", None, false)])]), 2, "not run with no failure before it");
    }

    /// GitHub fails the job when `timeout-minutes` runs out, whatever the step's own continue-on-error says.
    #[test]
    fn a_timeout_fails_even_under_continue_on_error() {
        let mut l = leg("native", &[("failed", None, true), ("not-run", None, true)]);
        (l.steps[0].reason, l.steps[0].timed_out) = (Some("timeout".into()), true);
        assert_eq!(verdict(&Report { rev: "x".into(), duration_ms: 0, legs: vec![l], error: None, notes: vec![] }), 1);
    }

    /// lkc's own flag says a step timed out, not its reason: that is masked, and a secret such as `time` turns it into
    /// `***out`. A timed-out step fails its leg for the render and the jobs that need it too, continue-on-error or not,
    /// as it fails the exit code.
    #[test]
    fn a_timed_out_step_fails_its_leg_whatever_its_reason_says() {
        let mut l = leg("native", &[("failed", None, true), ("not-run", None, true)]);
        (l.steps[0].reason, l.steps[0].timed_out) = (Some("***out".into()), true);
        assert_eq!(verdict(&Report { rev: "x".into(), duration_ms: 0, legs: vec![l.clone()], error: None, notes: vec![] }), 1);
        assert!(failed(&l), "the render and the jobs that need it see the failure");
        assert!(!failed(&leg("native", &[("failed", Some(3), true)])), "a continue-on-error failure that exited does not fail the leg");
    }
}
