//! The container engine `lkc ci` runs its Docker legs on, resolved only when a leg needs one, first that applies:
//! `DOCKER_HOST` as set; the current docker context when it answers (Docker Desktop open); colima's `lkc` profile,
//! started on demand without becoming the docker context. A run that uses that profile leaves a detached reaper
//! (`lkc ci-reap`, one at a time) that stops it once idle. Plus the `--cpus` cap of every container a leg starts.

use crate::ci_run;
use std::fs::File;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// `lkc ci`'s knobs, from its env, checked before anything runs.
#[derive(Debug, PartialEq)]
pub struct Settings {
    /// `LKC_CI_CPUS`: `--cpus` of each job and service container
    pub ci_cpus: Option<f64>,
    /// `LKC_ENGINE_CPUS`: the CPUs of a colima profile lkc starts
    pub engine_cpus: Option<u32>,
    /// `LKC_ENGINE_MEMORY_GIB`: its memory
    pub engine_mem: Option<f64>,
    /// `LKC_ENGINE_IDLE_MIN` (default 10): how long the profile stays up after a run
    pub idle: Duration,
}

/// The knobs as `var` (the env) gives them; an empty one is unset. `Err` names the first bad one.
pub fn settings(var: impl Fn(&str) -> Option<String>) -> Result<Settings, String> {
    fn parse<T: std::str::FromStr>(var: &dyn Fn(&str) -> Option<String>, k: &str, what: &str, ok: impl Fn(&T) -> bool) -> Result<Option<T>, String> {
        let v = var(k).filter(|v| !v.trim().is_empty());
        v.map(|v| v.trim().parse().ok().filter(&ok).ok_or_else(|| format!("{k} must be {what}, not {v:?}"))).transpose()
    }
    let positive = |n: &f64| n.is_finite() && *n > 0.0;
    let minutes = |n: &f64| *n >= 0.0 && Duration::try_from_secs_f64(n * 60.0).is_ok();
    Ok(Settings {
        ci_cpus: parse(&var, "LKC_CI_CPUS", "a positive number", positive)?,
        engine_cpus: parse(&var, "LKC_ENGINE_CPUS", "a positive whole number", |n: &u32| *n > 0)?,
        engine_mem: parse(&var, "LKC_ENGINE_MEMORY_GIB", "a positive number", positive)?,
        idle: Duration::from_secs_f64(parse(&var, "LKC_ENGINE_IDLE_MIN", "a number of minutes", minutes)?.unwrap_or(10.0) * 60.0),
    })
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get())
}

/// `--cpus` of each container: `given`, else half the `host`'s cores (at least 1); never over the `engine`'s count,
/// which docker refuses.
fn cpus(given: Option<f64>, host: usize, engine: Option<f64>) -> f64 {
    let n = given.unwrap_or((host / 2).max(1) as f64);
    engine.map_or(n, |e| n.min(e))
}

/// What the reaper does after a look.
#[derive(Debug, PartialEq)]
enum Next {
    Stop,
    /// look again after this long
    Wait(Duration),
    Quit,
}

/// The reaper's call at `now`: stop the profile when no run holds the stamp (`busy`), the last run ended (`stamped`)
/// over `idle` ago, and no lkc run's container runs there (`in_use`: `None` when the profile is down, `Some(true)` too
/// when docker ps failed). Anything else re-arms it: for the rest of `idle` after a fresh stamp, else a full `idle`. It
/// quits when there is no stamp to go by, or the profile is down and no run is starting it.
fn next(now: SystemTime, stamped: Option<SystemTime>, idle: Duration, busy: bool, in_use: Option<bool>) -> Next {
    let Some(stamped) = stamped else { return Next::Quit };
    if busy {
        return Next::Wait(idle);
    }
    let Some(in_use) = in_use else { return Next::Quit };
    match now.duration_since(stamped) {
        Ok(age) if age <= idle => Next::Wait(idle - age),
        Ok(_) if !in_use => Next::Stop,
        _ => Next::Wait(idle), // in use, or a stamp from the future
    }
}

/// Whether an `lkc.ci` container listed by its `lkc.ci.pid` labels, one per line, belongs to an lkc that still runs. A
/// killed run's containers are not in use (the next run sweeps them); one with no pid to read is.
// ponytail: a killed run's pid that another process took counts as in use, keeping the engine up until it exits
fn in_use(pids: &str) -> bool {
    pids.lines().any(|p| p.trim().parse::<i32>().map_or(true, |_| ci_run::alive(p)))
}

const PROFILE: &str = "lkc";

/// `c` run until `deadline`, its stdio as set: whether it succeeded, `None` once killed at the deadline.
fn until(c: &mut Command, deadline: Instant) -> Result<Option<bool>, String> {
    let mut child = c.spawn().map_err(|e| format!("{}: {e}", c.get_program().to_string_lossy()))?;
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => return Ok(Some(s.success())),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(None);
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// The `lkc` profile's docker socket (`unix://…`) while it runs; `None` when it doesn't, or colima says no socket.
fn colima_socket() -> Option<String> {
    let out = ci_run::feed(Command::new("colima").args(["status", "-p", PROFILE, "--json"]), b"", Instant::now() + Duration::from_secs(30)).ok()?;
    let v: serde_json::Value = serde_json::from_str(out.trim()).ok()?;
    v["docker_socket"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// `colima start -p lkc --activate=false`, so the user's docker context stays as it is, for 3 min at most. A new profile
/// gets max(2, half the cores) CPUs, 6 GiB and a 40 GiB disk; one that exists keeps its saved size, unless a knob is set.
/// `Err` is colima's last line, or the timeout.
fn start(s: &Settings) -> Result<(), String> {
    let exists = ci_run::feed(Command::new("colima").args(["list", "-p", PROFILE, "--json"]), b"", Instant::now() + Duration::from_secs(30)).is_ok();
    let mut c = Command::new("colima");
    c.args(["start", "-p", PROFILE]);
    if let Some(n) = s.engine_cpus.or((!exists).then(|| (cores() / 2).max(2) as u32)) {
        c.args(["--cpus", &n.to_string()]);
    }
    if let Some(m) = s.engine_mem.or((!exists).then_some(6.0)) {
        c.args(["--memory", &m.to_string()]);
    }
    if !exists {
        c.args(["--disk", "40"]);
    }
    // stderr to a file, not a pipe: a daemon colima leaves running could hold a pipe open for good. `lkc-ci-<pid>-`:
    // `sweep_tmp` removes it if this run is killed.
    let log = std::env::temp_dir().join(format!("lkc-ci-{}-colima.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let err = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    eprintln!("lkc: starting the local CI engine (colima profile {PROFILE})");
    let done = until(c.arg("--activate=false").stdin(Stdio::null()).stdout(Stdio::null()).stderr(err), Instant::now() + Duration::from_secs(180));
    let last = std::fs::read_to_string(&log).unwrap_or_default().lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("failed with no output").to_string();
    let _ = std::fs::remove_file(&log);
    match done {
        Ok(Some(true)) => Ok(()),
        Ok(Some(false)) => Err(format!("colima start -p {PROFILE}: {last}")),
        Ok(None) => Err(format!("colima start -p {PROFILE}: timed out after 3 min")),
        Err(e) => Err(e),
    }
}

/// `~/.cache/lkc/<name>`, a regular file, opened to `write` (created, its dirs 0700, if need be) or to read. `None`
/// when HOME is unset or anything on the way is not what lkc made: `~/.cache/lkc` or the file a symlink, the file not a
/// regular one. `engine.stamp`: when the last run that needed the engine ended, and a lock each one holds meanwhile.
/// `engine.start`: one colima start at a time.
fn cache_file(name: &str, write: bool) -> Option<File> {
    let dir = PathBuf::from(std::env::var_os("HOME")?).join(".cache/lkc");
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if !m.is_dir() => return None, // a symlink is not
        Ok(_) => {}
        Err(_) if write => std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?,
        Err(_) => return None,
    }
    // O_NONBLOCK: opening a FIFO waits otherwise
    let f = std::fs::OpenOptions::new().read(true).write(write).create(write).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(dir.join(name)).ok()?;
    f.metadata().ok()?.is_file().then_some(f)
}

fn flock(f: &File, op: libc::c_int) -> bool {
    // SAFETY: flock(2) on a file this process holds open
    unsafe { libc::flock(f.as_raw_fd(), op) == 0 }
}

/// A run's hold on the engine, from before it is resolved until the run ends: its shared lock on the stamp tells the
/// reaper a run is in progress. Dropped, it touches the stamp and releases it.
pub struct Hold(Option<File>);

impl Hold {
    /// The engine for this run's Docker legs, `DOCKER_HOST` set in this process for every docker call when lkc chose
    /// it, and the `--cpus` cap of each container set; or why there is none, which starts "docker is not running".
    pub fn engine(s: &Settings) -> Result<Hold, String> {
        // blocks while the reaper stops the profile (2 min at most); then this run finds it stopped and starts it
        let stamp = cache_file("engine.stamp", true).filter(|f| flock(f, libc::LOCK_SH));
        if let Some(f) = &stamp {
            let _ = f.set_modified(SystemTime::now());
        }
        let hold = Hold(stamp);
        let ncpu = resolve(s)?;
        let _ = ci_run::CPUS.set(cpus(s.ci_cpus, cores(), ncpu).to_string());
        Ok(hold)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            let _ = f.set_modified(SystemTime::now()); // closing it releases the lock
        }
    }
}

/// The engine's CPU count, if `docker info` says.
fn resolve(s: &Settings) -> Result<Option<f64>, String> {
    let info = || ci_run::docker(&["info", "--format", "{{.NCPU}}"]).map(|n| n.trim().parse().ok().filter(|n: &f64| *n > 0.0));
    let down = |e: String| format!("docker is not running: {e}");
    if std::env::var_os("DOCKER_HOST").is_some_and(|h| !h.is_empty()) {
        return info().map_err(down); // the user's choice, as it is
    }
    let ctx = match info() {
        Ok(n) => return Ok(n),
        Err(e) => e,
    };
    let on_path = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("colima").is_file()));
    if !on_path {
        return Err(down(format!("{ctx}; start Docker Desktop, or install colima (brew install colima)")));
    }
    // now, not when the run ends: a run stopped by Ctrl-C, or a start past its deadline, still leaves one
    spawn_reaper();
    // a second run waits for the first's start, then finds the profile up
    let _starting = cache_file("engine.start", true).filter(|f| flock(f, libc::LOCK_EX));
    let sock = match colima_socket() {
        Some(sock) => sock,
        None => {
            start(s).map_err(down)?;
            colima_socket().ok_or_else(|| down(format!("colima profile {PROFILE} has no docker socket")))?
        }
    };
    std::env::set_var("DOCKER_HOST", sock); // before any leg's thread
    info().map_err(down)
}

/// A detached `lkc ci-reap`, never waited for: it outlives this run. One is already alive: this one quits at once.
fn spawn_reaper() {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut c = Command::new(exe);
    c.arg("ci-reap").current_dir("/").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid(2) is async-signal-safe. A session of its own: neither a terminal's Ctrl-C or hangup nor the hook's
    // wait reaches it.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = c.spawn();
}

/// `lkc ci-reap`: looks every LKC_ENGINE_IDLE_MIN (or sooner, when the last run ended less than that ago) and stops the
/// `lkc` profile once `next` says so. One lives at a time, holding `reaper.lock` until it exits. It holds the stamp's
/// exclusive lock while it looks and stops, so a run that starts meanwhile waits, then starts the profile again and a
/// new reaper; that is why it lets go of `reaper.lock` before the stamp. A bad knob (the `lkc ci` that spawned it
/// refused it, so it was run by hand) does nothing.
pub fn reap() {
    let Ok(s) = settings(|k| std::env::var(k).ok()) else { return };
    let Some(me) = cache_file("reaper.lock", true).filter(|f| flock(f, libc::LOCK_EX | libc::LOCK_NB)) else { return };
    let mut wait = s.idle;
    loop {
        // ponytail: 1 s at least, so LKC_ENGINE_IDLE_MIN=0 doesn't spin while a run holds the stamp
        std::thread::sleep(wait.max(Duration::from_secs(1)));
        let stamp = cache_file("engine.stamp", false);
        let busy = stamp.as_ref().is_some_and(|f| !flock(f, libc::LOCK_EX | libc::LOCK_NB));
        let stamped = stamp.as_ref().and_then(|f| f.metadata().and_then(|m| m.modified()).ok());
        let containers = colima_socket().map(|sock| {
            let mut ps = Command::new("docker");
            ps.args(["ps", "--filter", "label=lkc.ci", "--format", "{{.Label \"lkc.ci.pid\"}}"]).env("DOCKER_HOST", sock);
            ci_run::feed(&mut ps, b"", Instant::now() + Duration::from_secs(30)).map_or(true, |pids| in_use(&pids)) // unread: in use
        });
        match next(SystemTime::now(), stamped, s.idle, busy, containers) {
            Next::Wait(d) => wait = d, // the stamp, and its lock, go here
            Next::Stop => {
                let _ = until(Command::new("colima").args(["stop", "-p", PROFILE]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()), Instant::now() + Duration::from_secs(120));
                drop(me);
                return;
            }
            Next::Quit => {
                drop(me);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn knobs(pairs: &[(&str, &str)]) -> Result<Settings, String> {
        settings(|k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
    }

    /// Each knob is a positive number (the engine's CPUs a whole one, as colima takes them; the idle time may be 0); an
    /// empty one is unset.
    #[test]
    fn knobs_are_positive_numbers() {
        assert_eq!(knobs(&[]), Ok(Settings { ci_cpus: None, engine_cpus: None, engine_mem: None, idle: Duration::from_secs(600) }));
        let all = [("LKC_CI_CPUS", "2.5"), ("LKC_ENGINE_CPUS", "4"), ("LKC_ENGINE_MEMORY_GIB", " 6 "), ("LKC_ENGINE_IDLE_MIN", "0.5")];
        assert_eq!(knobs(&all), Ok(Settings { ci_cpus: Some(2.5), engine_cpus: Some(4), engine_mem: Some(6.0), idle: Duration::from_secs(30) }));
        assert_eq!(knobs(&[("LKC_CI_CPUS", ""), ("LKC_ENGINE_IDLE_MIN", "0")]), Ok(Settings { ci_cpus: None, engine_cpus: None, engine_mem: None, idle: Duration::ZERO }));
        assert_eq!(knobs(&[("LKC_CI_CPUS", "0")]), Err("LKC_CI_CPUS must be a positive number, not \"0\"".into()));
        assert_eq!(knobs(&[("LKC_ENGINE_CPUS", "2.5")]), Err("LKC_ENGINE_CPUS must be a positive whole number, not \"2.5\"".into()));
        for (k, v) in [("LKC_CI_CPUS", "-1"), ("LKC_CI_CPUS", "NaN"), ("LKC_CI_CPUS", "inf"), ("LKC_ENGINE_CPUS", "0"), ("LKC_ENGINE_MEMORY_GIB", "lots"), ("LKC_ENGINE_IDLE_MIN", "-1"), ("LKC_ENGINE_IDLE_MIN", "1e300")] {
            assert!(knobs(&[(k, v)]).is_err_and(|e| e.starts_with(&format!("{k} must be "))), "{k}={v}");
        }
    }

    /// Half the host's cores (at least 1) unless LKC_CI_CPUS says otherwise, never over the engine's count: docker refuses
    /// a `--cpus` above it.
    #[test]
    fn the_cpu_cap_is_half_the_host_at_most_the_engine() {
        assert_eq!(cpus(None, 10, None), 5.0);
        assert_eq!(cpus(None, 10, Some(4.0)), 4.0);
        assert_eq!(cpus(None, 1, None), 1.0);
        assert_eq!(cpus(Some(2.5), 10, Some(4.0)), 2.5);
        assert_eq!(cpus(Some(64.0), 10, Some(4.0)), 4.0);
    }

    /// The reaper stops the profile only when no run holds the stamp, the last run ended over `idle` ago, and no lkc
    /// run's container runs there. A fresh stamp re-arms it for the rest of `idle`; a run, a container or a docker ps
    /// it can't read re-arms it for a full `idle`. It quits when the profile is down or there is no stamp.
    #[test]
    fn the_reaper_stops_an_idle_engine_and_rearms_otherwise() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let idle = Duration::from_secs(600);
        let ago = |s: u64| Some(now - Duration::from_secs(s));
        assert_eq!(next(now, ago(601), idle, false, Some(false)), Next::Stop);
        assert_eq!(next(now, ago(599), idle, false, Some(false)), Next::Wait(Duration::from_secs(1)), "a run ended under 10 min ago");
        assert_eq!(next(now, ago(601), idle, true, Some(false)), Next::Wait(idle), "a run holds it");
        assert_eq!(next(now, ago(601), idle, true, None), Next::Wait(idle), "a run holds it, the profile not up yet");
        assert_eq!(next(now, ago(601), idle, false, Some(true)), Next::Wait(idle), "an lkc run's container, or docker ps failed");
        assert_eq!(next(now, ago(601), idle, false, None), Next::Quit, "the profile is down");
        assert_eq!(next(now, None, idle, false, Some(false)), Next::Quit, "no stamp");
        assert_eq!(next(now, Some(now + Duration::from_secs(5)), idle, false, Some(false)), Next::Wait(idle), "a stamp from the future");
        assert_eq!(next(now, ago(1), Duration::ZERO, false, Some(false)), Next::Stop, "LKC_ENGINE_IDLE_MIN=0");
    }

    /// An `lkc.ci` container is in use while the lkc that started it runs; one whose pid label can't be read counts too.
    #[test]
    fn a_container_is_in_use_while_its_lkc_runs() {
        let dead = {
            let mut c = Command::new("true").spawn().unwrap();
            c.wait().unwrap();
            c.id().to_string()
        };
        assert!(!in_use(""), "none");
        assert!(!in_use(&format!("{dead}\n{dead}\n")), "orphans of a killed run");
        assert!(in_use(&format!("{dead}\n{}\n", std::process::id())));
        assert!(in_use("\n"), "a container with no pid label");
    }
}
