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

/// What the reaper saw of the profile.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Seen {
    /// not running
    Down,
    /// `docker ps` failed: no docker CLI, a daemon that doesn't answer
    Unread,
    /// an lkc run's container runs there
    InUse,
    Idle,
}

/// `Unread` looks in a row, a minute apart at most, at a stale profile no run holds before the reaper stops it anyway:
/// one whose docker can't be asked would otherwise stay up for good. About 5 min with the default idle time.
const STRIKES: u32 = 5;

/// What the reaper does after a look.
#[derive(Debug, PartialEq)]
enum Next {
    Stop,
    /// look again after this long
    Wait(Duration),
    Quit,
}

/// The reaper's call at `now`: stop the profile when no run holds the stamp (`busy`), the last run ended (`stamped`)
/// over `idle` ago, and the profile is `Seen::Idle`, or `Unread` for the `STRIKES`th look in a row (`strikes` counts
/// them). Anything else re-arms it: for the rest of `idle` after a fresh stamp, else a full `idle`. It quits when there
/// is no stamp to go by, or the profile is down and no run is starting it.
fn next(now: SystemTime, stamped: Option<SystemTime>, idle: Duration, busy: bool, seen: Seen, strikes: &mut u32) -> Next {
    let Some(stamped) = stamped else { return Next::Quit };
    let age = now.duration_since(stamped);
    let stale = age.as_ref().is_ok_and(|age| *age > idle);
    let (next, strike) = match (busy, seen) {
        (true, _) => (Next::Wait(idle), false),
        (false, Seen::Down) => (Next::Quit, false),
        // the rest of `idle`; a stamp from the future, all of it
        (false, _) if !stale => (Next::Wait(age.map_or(idle, |age| idle - age)), false),
        (false, Seen::Idle) => (Next::Stop, false),
        (false, Seen::InUse) => (Next::Wait(idle), false),
        (false, Seen::Unread) if *strikes + 1 >= STRIKES => (Next::Stop, true),
        (false, Seen::Unread) => (Next::Wait(idle.min(Duration::from_secs(60))), true),
    };
    *strikes = if strike { *strikes + 1 } else { 0 };
    next
}

/// Whether an `lkc.ci` container listed by its `lkc.ci.pid` labels, one per line, belongs to an lkc that still runs. A
/// killed run's containers are not in use (the next run sweeps them); one with no pid to read is.
// ponytail: a killed run's pid that another process took counts as in use, keeping the engine up until it exits
fn in_use(pids: &str) -> bool {
    pids.lines().any(|p| p.trim().parse::<i32>().map_or(true, |_| ci_run::alive(p)))
}

const PROFILE: &str = "lkc";

/// `c` run until `deadline`, its stdio as set, in a session of its own: whether it succeeded, `None` once killed at the
/// deadline with all it started. No terminal: a prompt (sudo) can never reach the hook's.
fn until(c: &mut Command, deadline: Instant) -> Result<Option<bool>, String> {
    // SAFETY: setsid(2) is async-signal-safe
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = c.spawn().map_err(|e| format!("{}: {e}", c.get_program().to_string_lossy()))?;
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => return Ok(Some(s.success())),
            None if Instant::now() >= deadline => {
                // SAFETY: kill(2) on the session's group this child leads; unreaped, its id can't go to another
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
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
/// gets max(2, half the cores) CPUs, 6 GiB and a 40 GiB disk; one that exists keeps its saved size, unless a knob is set,
/// and so does one a failed or slow `colima list` can't tell about. `Err` is colima's last line, or the timeout.
fn start(s: &Settings) -> Result<(), String> {
    // every profile, one JSON object a line: `list -p` fails for a profile that doesn't exist, as for any other reason
    let list = ci_run::feed(Command::new("colima").args(["list", "--json"]), b"", Instant::now() + Duration::from_secs(30));
    let named = |l: &str| serde_json::from_str::<serde_json::Value>(l).is_ok_and(|v| v["name"] == PROFILE);
    let exists = list.map_or(true, |out| out.lines().any(named));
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
        let held = stamp.is_some() && cache_file("reaper.lock", true).is_some();
        let hold = Hold(stamp);
        let ncpu = resolve(s, held)?;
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

/// The engine's CPU count, if `docker info` says. `held`: this run holds the stamp, and a reaper could hold its lock;
/// without both, nothing could stop a profile lkc starts, so colima's is not used.
fn resolve(s: &Settings, held: bool) -> Result<Option<f64>, String> {
    // no engine works without the CLI, and a reaper couldn't tell that a profile it watches is idle
    if Command::new("docker").arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
        return Err("docker CLI not found (brew install docker)".into());
    }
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
    if !held {
        let dir = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache/lkc");
        return Err(format!("colima's lkc profile can't be used: lkc can't hold {}/engine.stamp (a symlink, a read-only HOME, another owner?), so nothing would stop it; docker: {ctx}", dir.display()));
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
    let (mut wait, mut strikes) = (s.idle, 0);
    loop {
        // ponytail: 1 s at least, so LKC_ENGINE_IDLE_MIN=0 doesn't spin while a run holds the stamp
        std::thread::sleep(wait.max(Duration::from_secs(1)));
        let stamp = cache_file("engine.stamp", false);
        let busy = stamp.as_ref().is_some_and(|f| !flock(f, libc::LOCK_EX | libc::LOCK_NB));
        let stamped = stamp.as_ref().and_then(|f| f.metadata().and_then(|m| m.modified()).ok());
        let seen = colima_socket().map_or(Seen::Down, |sock| {
            let mut ps = Command::new("docker");
            ps.args(["ps", "--filter", "label=lkc.ci", "--format", "{{.Label \"lkc.ci.pid\"}}"]).env("DOCKER_HOST", sock);
            match ci_run::feed(&mut ps, b"", Instant::now() + Duration::from_secs(30)) {
                Ok(pids) if in_use(&pids) => Seen::InUse,
                Ok(_) => Seen::Idle,
                Err(_) => Seen::Unread,
            }
        });
        match next(SystemTime::now(), stamped, s.idle, busy, seen, &mut strikes) {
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
    /// run's container runs there. A fresh stamp re-arms it for the rest of `idle`; a run or a container for a full
    /// `idle`. It quits when the profile is down or there is no stamp.
    #[test]
    fn the_reaper_stops_an_idle_engine_and_rearms_otherwise() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let idle = Duration::from_secs(600);
        let ago = |s: u64| Some(now - Duration::from_secs(s));
        let look = |stamped, busy, seen| next(now, stamped, idle, busy, seen, &mut 0);
        assert_eq!(look(ago(601), false, Seen::Idle), Next::Stop);
        assert_eq!(look(ago(599), false, Seen::Idle), Next::Wait(Duration::from_secs(1)), "a run ended under 10 min ago");
        assert_eq!(look(ago(601), true, Seen::Idle), Next::Wait(idle), "a run holds it");
        assert_eq!(look(ago(601), true, Seen::Down), Next::Wait(idle), "a run holds it, the profile not up yet");
        assert_eq!(look(ago(601), false, Seen::InUse), Next::Wait(idle), "an lkc run's container");
        assert_eq!(look(ago(601), false, Seen::Down), Next::Quit, "the profile is down");
        assert_eq!(look(None, false, Seen::Idle), Next::Quit, "no stamp");
        assert_eq!(look(Some(now + Duration::from_secs(5)), false, Seen::Idle), Next::Wait(idle), "a stamp from the future");
        assert_eq!(next(now, ago(1), Duration::ZERO, false, Seen::Idle, &mut 0), Next::Stop, "LKC_ENGINE_IDLE_MIN=0");
    }

    /// A stale profile whose docker can't be asked (no docker CLI, a daemon that doesn't answer) is stopped after
    /// `STRIKES` such looks in a row, a minute apart at most; any other look starts the count again.
    #[test]
    fn the_reaper_stops_a_stale_profile_it_cant_ask_after_some_looks() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let idle = Duration::from_secs(600);
        let stale = Some(now - Duration::from_secs(601));
        let mut strikes = 0;
        for _ in 1..STRIKES {
            assert_eq!(next(now, stale, idle, false, Seen::Unread, &mut strikes), Next::Wait(Duration::from_secs(60)));
        }
        assert_eq!(next(now, stale, idle, false, Seen::Unread, &mut strikes), Next::Stop, "{STRIKES} looks");
        for reset in [(stale, true, Seen::Unread), (stale, false, Seen::InUse), (Some(now - Duration::from_secs(5)), false, Seen::Unread)] {
            let mut strikes = STRIKES - 1;
            assert_ne!(next(now, reset.0, idle, reset.1, reset.2, &mut strikes), Next::Stop, "{reset:?}");
            assert_eq!(strikes, 0, "{reset:?} starts the count again");
        }
        assert_eq!(next(now, stale, Duration::ZERO, false, Seen::Unread, &mut 0), Next::Wait(Duration::ZERO), "LKC_ENGINE_IDLE_MIN=0");
    }

    /// Past its deadline `until` kills what the command started too: it leads a session of its own.
    #[test]
    fn until_kills_the_commands_whole_group_at_the_deadline() {
        let pid_file = std::env::temp_dir().join(format!("lkc-until-{}", std::process::id()));
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let t = Instant::now();
        assert_eq!(until(Command::new("sh").args(["-c", &script]).stdin(Stdio::null()), t + Duration::from_millis(500)), Ok(None));
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        let sleep = std::fs::read_to_string(&pid_file).unwrap();
        let _ = std::fs::remove_file(&pid_file);
        let gone = (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            !ci_run::alive(&sleep)
        });
        assert!(gone, "the command's `sleep 30` ({}) outlived the deadline", sleep.trim());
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
