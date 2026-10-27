//! The steps of one leg, wherever it runs: in its job container (`ci_run`) or in a temp dir on this Mac (`ci_native`).
//! Each `run:` step gets GitHub's env, `$GITHUB_ENV` and `$GITHUB_PATH` carry over to the steps after it, and its
//! output, every secret masked, goes to `.looka/ci/<sha12>/<leg key>/<n>.log`. A step whose `if:` or text reads `env`
//! or `steps` after one that ran is planned when reached, against `$GITHUB_ENV` and the `steps` context so far
//! (`$GITHUB_OUTPUT`, outcome, conclusion); a step lkc stood in for or couldn't plan is unknown in that context, and so
//! is all a step that ran on what lkc doesn't know hands on (`workflow::SoFar`).

use crate::ci_run::{mask, LegResult, StepResult};
use crate::expr;
use crate::safe;
use crate::workflow::{self, Leg, SoFar, StepKind};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

/// Where a leg's steps run.
pub trait Host {
    /// `GITHUB_WORKSPACE`, `RUNNER_OS`, `RUNNER_ARCH`, the dir that holds the step scripts and `$GITHUB_*` files, and
    /// `RUNNER_TEMP`, a dir of the leg's own.
    fn runner(&self) -> [&str; 5];
    /// The leg's deadline.
    fn deadline(&self) -> Instant;
    /// Runs `script` as step `n` in `wd`, by `shell`, GitHub's command line with `{0}` for the script's file, until
    /// `until`, the leg's deadline or the step's own, sooner. (exit code, stdout and stderr together, timed out)
    fn exec(&self, n: usize, script: &str, shell: &str, wd: &str, env: &BTreeMap<String, String>, until: Instant) -> Result<(Option<i32>, Vec<u8>, bool), String>;
    /// A file a step wrote; "" when it wrote none.
    fn read(&self, path: &str) -> String;
    /// PATH before any `$GITHUB_PATH` entry.
    fn base_path(&self) -> Result<String, String>;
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

/// What GitHub's runner refuses to set through `$GITHUB_ENV`, in any case (`SetEnvFileCommand`'s block list).
const BLOCKED: [&str; 1] = ["NODE_OPTIONS"];

/// What steps hand to the ones after them besides `SoFar`: `$GITHUB_PATH` entries.
#[derive(Default)]
struct Carried {
    path: Vec<String>,
    base_path: String, // the host's PATH, read once the first entry arrives
}

impl Carried {
    /// A step's env, as GitHub's runner orders it: its defaults, the workflow's and job's `env:`, then `$GITHUB_ENV`
    /// (`carried`), then the step's own `env:` (`own_keys`), which nothing carried overrides. `env` is the planned one,
    /// all three levels merged. `$GITHUB_PATH` entries go in front of PATH, the latest first: the step's own PATH when
    /// its env has one, else the host's.
    #[allow(clippy::too_many_arguments)]
    fn env_for(&self, host: &dyn Host, leg: &Leg, sha: &str, n: usize, carried: &BTreeMap<String, String>, env: &Map<String, Value>, own_keys: &[String]) -> BTreeMap<String, String> {
        let [ws, os, arch, gh, temp] = host.runner();
        let github = |k: &str| leg.github.get(k).map(expr::text).unwrap_or_default();
        let (repo, head, base) = (github("repository"), github("head_ref"), github("base_ref"));
        let defaults = [("CI", "true"), ("GITHUB_ACTIONS", "true"), ("GITHUB_WORKSPACE", ws), ("GITHUB_SHA", sha), ("GITHUB_REF", "refs/pull/0/merge"), ("GITHUB_EVENT_NAME", "pull_request"), ("GITHUB_REPOSITORY", &repo), ("GITHUB_HEAD_REF", &head), ("GITHUB_BASE_REF", &base), ("RUNNER_OS", os), ("RUNNER_ARCH", arch), ("RUNNER_TEMP", temp)];
        let mut e: BTreeMap<String, String> = defaults.map(|(k, v)| (k.to_string(), v.to_string())).into();
        e.extend(env.iter().map(|(k, v)| (k.clone(), expr::text(v))));
        e.extend(carried.iter().filter(|(k, _)| !own_keys.contains(k)).map(|(k, v)| (k.clone(), v.clone())));
        // in front of the PATH the step has (its env's, at any level or from `$GITHUB_ENV`), else the host's, as the
        // runner prepends them
        if !self.path.is_empty() {
            let base = e.get("PATH").unwrap_or(&self.base_path).clone();
            e.insert("PATH".into(), self.path.iter().rev().chain([&base]).cloned().collect::<Vec<_>>().join(":"));
        }
        // nothing reads `$GITHUB_STEP_SUMMARY` or `$GITHUB_STATE` back: a step only needs somewhere to write them
        for (k, f) in [("GITHUB_ENV", "env"), ("GITHUB_PATH", "path"), ("GITHUB_OUTPUT", "output"), ("GITHUB_STEP_SUMMARY", "summary"), ("GITHUB_STATE", "state")] {
            e.insert(k.into(), format!("{gh}/{f}{n}"));
        }
        e
    }

    /// Reads step `n`'s `$GITHUB_*` files back into `carried` and the PATH entries, and returns its outputs
    /// (`$GITHUB_OUTPUT`), for `steps.<id>.outputs`. A malformed file fails the step, as on GitHub. A key the runner
    /// refuses in `$GITHUB_ENV` (`BLOCKED`, any case) is left out, and the step's `warn` says so.
    fn fold(&mut self, host: &dyn Host, n: usize, carried: &mut BTreeMap<String, String>, warn: &mut Vec<String>) -> Result<Map<String, Value>, String> {
        let gh = host.runner()[3];
        let cat = |f: &str| host.read(&format!("{gh}/{f}{n}"));
        let env = file_cmds(&cat("env")).map_err(|e| format!("GITHUB_ENV: {e}"))?;
        let outputs = file_cmds(&cat("output")).map_err(|e| format!("GITHUB_OUTPUT: {e}"))?;
        let path: Vec<String> = cat("path").lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
        if !path.is_empty() && self.base_path.is_empty() {
            self.base_path = host.base_path().map_err(|e| format!("GITHUB_PATH: {e}"))?.trim().to_string();
        }
        for (k, v) in env {
            if BLOCKED.iter().any(|b| b.eq_ignore_ascii_case(&k)) {
                warn.push(format!("$GITHUB_ENV can't set {k} (GitHub's runner refuses it)"));
            } else {
                carried.insert(k, v);
            }
        }
        self.path.extend(path);
        Ok(outputs.into_iter().map(|(k, v)| (k, Value::String(v))).collect())
    }
}

/// Whether the steps `before` one stopped at a failure GitHub stops at too: the last failed one exited, other than 127
/// (command not found, which may be a tool this host lacks). A timeout has no exit code.
pub fn after_failure(before: &[StepResult]) -> bool {
    before.iter().rev().find(|s| s.status == "failed").is_some_and(|s| s.exit_code.is_some_and(|c| c != 127))
}

/// Runs the leg's steps on `host` into `out` (`ci_run::planned`'s, the same steps in order). A failed step stops the
/// leg unless it continues on error, and the leg's deadline stops it too; a step not run past the stop says so when
/// GitHub would not run it either (`after_failure`). A `Late` step is planned when reached, from what the steps before
/// it handed on (`SoFar`). Logs go in `logs`, which is `.looka/ci/<sha12>/<key>` under the root.
pub fn run(host: &dyn Host, leg: &Leg, out: &mut LegResult, sha: &str, logs: &Path, key: &str, masks: &[String]) {
    let (mut carried, mut so_far, mut stopped) = (Carried::default(), SoFar::default(), false);
    for (i, (planned, r)) in leg.steps.iter().zip(out.steps.iter_mut()).enumerate() {
        if stopped {
            continue;
        }
        let mut step = workflow::plan_late(planned, &so_far);
        if matches!(planned.kind, StepKind::Late(_)) {
            workflow::in_workspace(&mut step.kind, host.runner()[0]);
            if let StepKind::Skip(why) = &step.kind {
                (r.status, r.reason) = ("skipped".into(), Some(mask(why, masks)));
            }
            r.warnings = step.warnings.clone();
            r.continue_on_error = step.continue_on_error || leg.continue_on_error;
        }
        let StepKind::Run { script, shell, wd, env } = &step.kind else {
            let off = step.kind == StepKind::Off;
            if off || step.kind == StepKind::Noop {
                r.status = "passed".into();
            }
            // a step GitHub skips reads `skipped`; one lkc stood in for or left out, null: what it gives is unknown here,
            // and so is any env key it may have set (an action exports some: `JAVA_HOME`, `pythonLocation`, ...)
            if let Some(id) = &step.id {
                so_far.steps.insert(id.clone(), if off { json!({"outputs": {}, "outcome": "skipped", "conclusion": "skipped"}) } else { Value::Null });
            }
            let open = format!("{{key}} may come from {}", step.name);
            if !off && !so_far.open.contains(&open) {
                so_far.open.push(open);
            }
            continue;
        };
        let (n, t) = (i + 1, Instant::now());
        let wd = Path::new(host.runner()[0]).join(wd.as_deref().unwrap_or("")).display().to_string();
        // its own `timeout-minutes` fails the step, which continue-on-error still covers (GitHub's runner applies it to a
        // timeout too); the leg's deadline ends the leg whatever the step says
        let end = host.deadline();
        let until = step.timeout.map_or(end, |d| (t + d).min(end));
        let ran = host.exec(n, script, shell, &wd, &carried.env_for(host, leg, sha, n, &so_far.env, env, &step.env_keys), until);
        r.duration_ms = t.elapsed().as_millis() as u64;
        let (mut timed_out, mut outputs) = (false, Map::new());
        let ok = match ran {
            Err(e) => {
                r.reason = Some(mask(&e, masks));
                false
            }
            Ok((code, bytes, timeout)) => {
                let leg_out = timeout && until >= end; // the leg's time ran out, not only the step's
                (r.exit_code, timed_out, r.timed_out) = (code, leg_out, leg_out);
                match safe::write(&logs.join(format!("{n}.log")), mask(&String::from_utf8_lossy(&bytes), masks).as_bytes()) {
                    Ok(()) => r.log = Some(format!(".looka/ci/{}/{key}/{n}.log", &sha[..12])),
                    Err(e) => r.reason = Some(e),
                }
                let folded = if timeout { Err("timeout".to_string()) } else { carried.fold(host, n, &mut so_far.env, &mut r.warnings) };
                match folded {
                    Ok(o) => {
                        outputs = o;
                        code == Some(0)
                    }
                    Err(e) => {
                        r.reason = Some(mask(&e, masks));
                        false
                    }
                }
            }
        };
        r.status = if ok { "passed" } else { "failed" }.into();
        // a step that ran on what lkc doesn't know hands on nothing known: not its outputs or outcome, not what it set
        // through `$GITHUB_ENV`, nor what any step after it does, which may run on that (`SoFar::taint`)
        for w in &step.taint {
            if !so_far.taint.contains(w) {
                so_far.taint.push(w.clone());
            }
        }
        if let Some(id) = &step.id {
            if so_far.taint.is_empty() {
                let (outcome, conclusion) = (if ok { "success" } else { "failure" }, if ok || step.continue_on_error { "success" } else { "failure" });
                so_far.steps.insert(id.clone(), json!({"outputs": outputs, "outcome": outcome, "conclusion": conclusion}));
            } else {
                so_far.unknown_steps.insert(id.clone(), so_far.taint.clone());
            }
        }
        if timed_out {
            out.reason = Some("timeout".into());
        }
        stopped = timed_out || (!ok && !step.continue_on_error);
    }
    for i in 0..out.steps.len() {
        if out.steps[i].status == "not-run" && after_failure(&out.steps[..i]) {
            out.steps[i].reason = Some("after a failed step".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host whose `slow` script runs until it is stopped, at `until`; it notes how far off each step's `until` was.
    struct Fake {
        end: Instant,
        until: std::cell::RefCell<Vec<u64>>,
    }

    impl Host for Fake {
        fn runner(&self) -> [&str; 5] {
            ["/w", "Linux", "ARM64", "/gh", "/t"]
        }
        fn deadline(&self) -> Instant {
            self.end
        }
        fn exec(&self, _: usize, script: &str, _: &str, _: &str, _: &BTreeMap<String, String>, until: Instant) -> Result<(Option<i32>, Vec<u8>, bool), String> {
            self.until.borrow_mut().push(until.saturating_duration_since(Instant::now()).as_secs().div_ceil(60));
            Ok(if script == "slow" { (None, vec![], true) } else { (Some(0), vec![], false) })
        }
        fn read(&self, _: &str) -> String {
            String::new()
        }
        fn base_path(&self) -> Result<String, String> {
            Ok(String::new())
        }
    }

    /// A step runs until its own `timeout-minutes` or the leg's deadline, sooner. Past its own, it fails as a timeout
    /// and the leg goes on under its continue-on-error; past the leg's, the leg ends (`timed_out`, the leg's reason).
    #[test]
    fn a_step_runs_until_its_own_timeout_or_the_legs() {
        let src = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: slow\n        timeout-minutes: 2\n        continue-on-error: true\n      - run: fast\n      - run: slow\n        timeout-minutes: 90\n      - run: fast\n";
        let leg = workflow::legs(".github/workflows/ci.yml", src, &[], &workflow::pr_ctx(&"a".repeat(40), "acme/app", "f", "main", "", Map::new())).remove(0);
        let logs = std::env::temp_dir().join(format!("lkc-steps-{}", std::process::id()));
        std::fs::create_dir_all(&logs).unwrap();
        let host = Fake { end: Instant::now() + std::time::Duration::from_secs(60 * 60), until: Default::default() };
        let mut out = crate::ci_run::planned(&leg, &[]);
        run(&host, &leg, &mut out, &"a".repeat(40), &logs, "k", &[]);
        let _ = std::fs::remove_dir_all(&logs);
        let got: Vec<_> = out.steps.iter().map(|s| (s.status.as_str(), s.reason.as_deref(), s.timed_out)).collect();
        assert_eq!(got, [("failed", Some("timeout"), false), ("passed", None, false), ("failed", Some("timeout"), true), ("not-run", None, false)]);
        assert_eq!((host.until.into_inner(), out.reason.as_deref()), (vec![2, 60, 60], Some("timeout")), "minutes to each step's until");
    }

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
}
