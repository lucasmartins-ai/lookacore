//! The planning layer of `lkc ci`: from a workflow's text at a commit, which legs exist (a job, or one entry
//! of its matrix), where each runs, which image it uses and what each of its steps does. Pure apart from
//! `plan`, which reads git; nothing here runs a step. The executor consumes the `Leg`s.

use crate::expr::{self, Ctx};
use crate::yaml;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Where {
    Docker,
    Native,
    GithubOnly,
    NotRun,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepKind {
    /// `env` is the whole environment of the step: workflow, then job, then step.
    Run { script: String, shell: String, wd: Option<String>, env: Map<String, Value> },
    /// An action lkc stands in for: the workspace, the image or the caches cover it (checkout, setup-*, cache, artifacts).
    Noop,
    /// Its `if:` is false, here and on GitHub, which skips it: `steps.<id>` reads `skipped`.
    Off,
    /// Left out, with the reason to report: `unsupported-uses: x/y@v1`, `unsupported-expression: …`, `unsupported-if: …`,
    /// `if: unknown locally (…)`.
    Skip(String),
    /// A step a field of which reads `env` or `steps` after a step that may change them: `$GITHUB_ENV`, `$GITHUB_OUTPUT`,
    /// what an action exports and how the steps before it went decide it, so it is planned when it is reached
    /// (`plan_late`).
    Late(Box<Late>),
}

/// What `plan_late` needs to plan a step as `step_kind` does: the step, and what it sees besides itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Late {
    step: Value,
    cx: Ctx,
    warn: Vec<String>,
    shell: Option<String>,
    wd: Option<String>,
    actions: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub name: String,
    /// its `id:`, which the `steps` context goes by
    pub id: Option<String>,
    /// the keys of its own `env:`, which come last in its process env, after what `$GITHUB_ENV` carried
    pub env_keys: Vec<String>,
    pub line: usize,
    pub kind: StepKind,
    pub continue_on_error: bool,
    /// its own `timeout-minutes`, whole minutes as GitHub's runner reads it: past it the step fails as a timeout
    pub timeout: Option<std::time::Duration>,
    /// `secret X was empty` for each `secrets.X` the leg's secrets lack, and `var X was empty` for each `vars.X` its vars
    /// lack, in what this step runs (its `if:`, script, `working-directory`, or its env, which includes the workflow's
    /// and job's, and the job's `if:`); the empty substitution is kept. A step that runs nothing has only the secrets and
    /// vars its own `env:`, `if:` and `with:` read.
    pub warnings: Vec<String>,
    /// why what it hands on (what it sets through `$GITHUB_ENV` and `$GITHUB_OUTPUT`, its outcome) rests on what lkc
    /// doesn't know: what it ran on that lkc doesn't know (a missing secret, ...), in its text or its env
    pub taint: Vec<String>,
    /// The toolchain a setup action pins, `(tool, version)`: node, python, go or rust, the version `None` when it is
    /// given in a way lkc can't read; any other `actions/setup-*` (java, dotnet, …) as its name, the version `None`. A
    /// Docker leg has it as its image; a native leg checks the host against it.
    pub setup: Option<(String, Option<String>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Service {
    pub name: String,
    pub image: String,
    pub env: Map<String, Value>,
    /// the `--health-cmd` of the service's `options`
    pub health: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Leg {
    /// `<job>[-<matrix values joined by ->]`, verbatim: the executor must not trust it as a path component
    pub id: String,
    pub workflow: String,
    pub job: String,
    pub job_line: usize,
    pub matrix: Map<String, Value>,
    pub runs_on: String,
    pub at: Where,
    pub image: Option<String>,
    /// `.looka/ci/<job>.Dockerfile`, which replaces `image` when the repo commits one
    pub dockerfile: Option<String>,
    /// why the leg is `NotRun`: `needs-image`, `unsupported-if: …`, `if: unknown locally (…)`, `invalid on GitHub: …`,
    /// `unsupported-runs-on: …`, `unsupported-yaml`, …
    pub reason: Option<String>,
    pub services: Vec<Service>,
    /// planned for `Docker` and `Native` legs only
    pub steps: Vec<Step>,
    pub timeout_min: u64,
    /// names of the jobs this one needs, as written; every leg comes after all legs of those jobs
    pub needs: Vec<String>,
    /// the `github` context it was planned in, where a step's `GITHUB_REPOSITORY`, `GITHUB_HEAD_REF` and
    /// `GITHUB_BASE_REF` come from
    pub github: Map<String, Value>,
    /// the job's own `continue-on-error`: a failed step still ends the leg, as GitHub ends the job, but is reported
    /// continue-on-error, so it fails nothing
    pub continue_on_error: bool,
}

impl Leg {
    fn new(workflow: &str, job: &str, job_line: usize) -> Leg {
        Leg {
            id: job.into(),
            workflow: workflow.into(),
            job: job.into(),
            job_line,
            matrix: Map::new(),
            runs_on: String::new(),
            at: Where::NotRun,
            image: None,
            dockerfile: None,
            reason: None,
            services: vec![],
            steps: vec![],
            timeout_min: 15,
            needs: vec![],
            github: Map::new(),
            continue_on_error: false,
        }
    }

    fn not_run(mut self, reason: impl Into<String>) -> Leg {
        self.at = Where::NotRun;
        self.reason = Some(reason.into());
        self
    }
}

/// `github.workspace` as a native leg is planned: its temp dir only exists when it runs, and `run_native` puts it in
/// place of this, in each step's script, shell, `working-directory` and env (`in_workspace`).
pub const NATIVE_WS: &str = "/__lkc_native_ws__";

/// A `Run` step with the workspace `ws` in place of `NATIVE_WS`; any other kind as it is.
pub fn in_workspace(kind: &mut StepKind, ws: &str) {
    if let StepKind::Run { script, shell, wd, env } = kind {
        let at = |s: &str| s.replace(NATIVE_WS, ws);
        (*script, *shell, *wd) = (at(script), at(shell), wd.as_deref().map(at));
        env.values_mut().for_each(|v| *v = Value::from(at(&expr::text(v))));
    }
}

/// The context of a pull request build of `sha`: what `github.*`, `runner.*` and `secrets.*` read in a leg. `plan` adds
/// `vars.*`. The event is what a push here makes on GitHub: an open, ready (not draft), unmerged PR from this repo (not
/// a fork) at `sha`, its author and sender a `User`. `repository` (`owner/name`), `head_ref`, `base_ref` (the default
/// branch) and `login` (who pushes: `github.actor` too) are "" when lkc doesn't know them, and so is every field taken from them: an `if:`
/// that reads one is unknown, never a guess. Left unknown too: the PR's number, title, body, labels, base sha,
/// `before`, and `github.event.action`, which `cond` tries per action.
pub fn pr_ctx(sha: &str, repository: &str, head_ref: &str, base_ref: &str, login: &str, secrets: Map<String, Value>) -> Ctx {
    let obj = |kv: &[(&str, &str)]| kv.iter().map(|(k, v)| (k.to_string(), Value::from(*v))).collect::<Map<String, Value>>();
    let mut github = obj(&[("sha", sha), ("ref", "refs/pull/0/merge"), ("event_name", "pull_request"), ("workspace", "/work")]);
    let mut pr = json!({"head": {"sha": sha, "repo": {"fork": false}}, "base": {}, "draft": false, "state": "open", "merged": false, "user": {"type": "User"}});
    let mut event = json!({"after": sha, "sender": {"type": "User"}, "repository": {}});
    if let Some((owner, name)) = repository.split_once('/') {
        let repo = json!({"full_name": repository, "name": name, "owner": {"login": owner}});
        github.insert("repository".into(), repository.into());
        github.insert("repository_owner".into(), owner.into());
        event["repository"] = repo.clone();
        pr["base"]["repo"] = repo.clone();
        pr["head"]["repo"] = repo;
        pr["head"]["repo"]["fork"] = false.into();
    }
    if !head_ref.is_empty() {
        github.insert("head_ref".into(), head_ref.into());
        pr["head"]["ref"] = head_ref.into();
    }
    if !base_ref.is_empty() {
        github.insert("base_ref".into(), base_ref.into());
        pr["base"]["ref"] = base_ref.into();
        event["repository"]["default_branch"] = base_ref.into();
    }
    if !login.is_empty() {
        github.insert("actor".into(), login.into());
        pr["user"]["login"] = login.into();
        event["sender"]["login"] = login.into();
    }
    event["pull_request"] = pr;
    github.insert("event".into(), event);
    Ctx {
        github,
        runner: obj(&[("os", "Linux"), ("arch", "ARM64")]),
        secrets,
        ..Ctx::default()
    }
}

// ---- where things are in the source: yaml::parse keeps no line numbers ----

struct Ln<'a> {
    no: usize, // 1-based
    ind: usize,
    text: &'a str,
}

/// The non-blank, non-comment lines.
fn scan(src: &str) -> Vec<Ln<'_>> {
    src.lines()
        .enumerate()
        .filter_map(|(i, raw)| {
            let text = raw.trim_start();
            (!text.is_empty() && !text.starts_with('#')).then(|| Ln { no: i + 1, ind: raw.len() - text.len(), text })
        })
        .collect()
}

fn is_item(t: &str) -> bool {
    t == "-" || t.starts_with("- ")
}

/// `name` of a `name:` or `name: value` line.
fn key_of(t: &str) -> Option<&str> {
    if let Some(q) = t.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let end = t[1..].find(q)? + 1;
        return t[end + 1..].starts_with(':').then(|| &t[1..end]);
    }
    let at = t.find(": ").or_else(|| t.strip_suffix(':').map(str::len))?;
    Some(t[..at].trim_end()) // `test :` is the key `test`, as yaml::parse reads it
}

/// The lines nested under line `at`: deeper ones, and `- ` items at its own indentation (GitHub style lists).
fn body(ls: &[Ln], at: usize) -> (usize, usize) {
    let ind = ls[at].ind;
    let end = (at + 1..ls.len()).find(|&j| ls[j].ind < ind || (ls[j].ind == ind && !is_item(ls[j].text)));
    (at + 1, end.unwrap_or(ls.len()))
}

/// The lines of a range at the indentation of its first line.
fn kids(ls: &[Ln], (lo, hi): (usize, usize)) -> Vec<usize> {
    match ls.get(lo).filter(|_| lo < hi) {
        Some(first) => (lo..hi).filter(|&j| ls[j].ind == first.ind).collect(),
        None => vec![],
    }
}

fn child(ls: &[Ln], range: (usize, usize), key: &str) -> Option<usize> {
    kids(ls, range).into_iter().find(|&j| key_of(ls[j].text) == Some(key))
}

/// Jobs in source order, as (name, index into `ls`).
fn jobs_at(ls: &[Ln]) -> Vec<(String, usize)> {
    let Some(j) = child(ls, (0, ls.len()), "jobs") else { return vec![] };
    kids(ls, body(ls, j)).into_iter().filter_map(|k| key_of(ls[k].text).map(|n| (n.to_string(), k))).collect()
}

fn steps_at(ls: &[Ln], job: usize) -> Vec<usize> {
    let Some(s) = child(ls, body(ls, job), "steps") else { return vec![] };
    kids(ls, body(ls, s)).into_iter().filter(|&k| is_item(ls[k].text)).map(|k| ls[k].no).collect()
}

fn matrix_keys(ls: &[Ln], job: usize) -> Vec<String> {
    let Some(st) = child(ls, body(ls, job), "strategy") else { return vec![] };
    let Some(m) = child(ls, body(ls, st), "matrix") else { return vec![] };
    kids(ls, body(ls, m)).into_iter().filter_map(|k| key_of(ls[k].text).map(str::to_string)).collect()
}

/// The 1-based line of every `- ` step of `job` (`<job>:` one level under `jobs:`, then `steps:` in it).
#[allow(dead_code)] // Task 5's interface; only its tests call it so far
pub fn step_lines(src: &str, job: &str) -> Vec<usize> {
    let ls = scan(src);
    jobs_at(&ls).into_iter().find(|(n, _)| n == job).map_or(vec![], |(_, i)| steps_at(&ls, i))
}

// ---- planning ----

/// The `github.event.action`s a push to a PR may run the workflow with: `opened`, `synchronize` and `reopened` for
/// `pull_request` with no `types:` (GitHub's default), else those of them its `types:` lists. None: a push doesn't run
/// it (no `pull_request`, a `types: [closed]` teardown). The push itself is a `synchronize`, but the run stands for the
/// PR's opening as well.
fn pr_actions(on: &Value) -> Vec<&'static str> {
    let all = ["opened", "synchronize", "reopened"];
    match on {
        Value::String(s) if s == "pull_request" => all.to_vec(),
        Value::Array(a) if a.iter().any(|v| v == "pull_request") => all.to_vec(),
        Value::Object(m) => match m.get("pull_request").map(|pr| &pr["types"]) {
            None => vec![],
            Some(Value::Null) => all.to_vec(),
            Some(t) => all.into_iter().filter(|a| t.as_array().map_or(t == *a, |ts| ts.iter().any(|v| v == *a))).collect(),
        },
        _ => vec![],
    }
}

/// Anchors, aliases and merge keys: `yaml::parse` does not resolve them and would misread the file silently.
fn has_anchors(src: &str) -> bool {
    let re = Regex::new(r"(?:^|[:,\[{-])[ \t]*(?:[&*][A-Za-z0-9_-]+|<<:)").unwrap();
    src.lines().filter(|l| !l.trim_start().starts_with('#')).any(|l| re.is_match(l))
}

fn needs_of(job: &Value) -> Vec<String> {
    match &job["needs"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => vec![],
    }
}

/// Source order, except that a job comes after every job it needs (a cycle just keeps source order).
fn in_needs_order(mut rest: Vec<String>, jobs: &Value) -> Vec<String> {
    let mut done: Vec<String> = vec![];
    while !rest.is_empty() {
        let ready = rest.iter().position(|n| needs_of(&jobs[n.as_str()]).iter().all(|d| done.contains(d) || !rest.contains(d)));
        done.push(rest.remove(ready.unwrap_or(0)));
    }
    done
}

fn ex<T>(r: Result<T, String>) -> Result<T, String> {
    r.map_err(|e| format!("unsupported-expression: {e}"))
}

/// An `if:` value: with or without `${{ }}`, evaluated once per `github.event.action` the run stands for (`actions`,
/// never empty). `Err` is the reason to report: `unsupported-if: …` for what lkc can't evaluate, `if: unknown locally
/// (…)` for a result that rests on what this host lacks (a secret, a `github` or `github.event` field), or that differs
/// between those actions. Missing secrets and vars are noted in `warn`.
fn cond(s: &str, cx: &Ctx, warn: &mut Vec<String>, actions: &[&str]) -> Result<bool, String> {
    let (mut yes, mut no) = (vec![], vec![]);
    for a in actions {
        let mut cx = cx.clone();
        if let Some(Value::Object(event)) = cx.github.get_mut("event") {
            event.insert("action".into(), (*a).into());
        }
        let mut unknown = vec![];
        let v = expr::eval_known(expr::wrapped(s).unwrap_or(s), &cx, warn, &mut unknown).map_err(|e| format!("unsupported-if: {e}"))?;
        if !unknown.is_empty() {
            return Err(format!("if: unknown locally ({})", unknown.join("; ")));
        }
        if expr::truthy(&v) { yes.push(*a) } else { no.push(*a) }
    }
    match (yes.is_empty(), no.is_empty()) {
        (false, false) => Err(format!("if: unknown locally (true when github.event.action is {}, false when {})", yes.join(" or "), no.join(" or "))),
        (yes_empty, _) => Ok(!yes_empty),
    }
}

/// The contexts each place allows, as GitHub's context-availability table has them (the workflow parser's schema where
/// the two differ: a container or service `env` may read `steps`): the job fields that may read a matrix, and what the
/// others add.
const MATRIX_CTX: [&str; 6] = ["github", "needs", "strategy", "matrix", "vars", "inputs"];
const STEP_CTX: [&str; 5] = ["job", "runner", "env", "secrets", "steps"];

/// Every string in `v`, at any depth.
fn strings(v: &Value) -> Vec<&str> {
    match v {
        Value::String(s) => vec![s],
        Value::Array(a) => a.iter().flat_map(strings).collect(),
        Value::Object(m) => m.values().flat_map(strings).collect(),
        _ => vec![],
    }
}

/// Why GitHub rejects the file for this job: an expression that reads a context its place doesn't allow, whether
/// evaluation would reach it or not (an `if:` is one with or without `${{ }}`; elsewhere each `${{ }}` in a string
/// counts, at any depth), an expression in a step's `shell` (none allowed), or a step id used twice (in any case).
fn invalid(wf: &Value, job: &Value) -> Option<String> {
    let with = |extra: &[&'static str]| MATRIX_CTX.iter().chain(extra).copied().collect::<Vec<_>>();
    let check = |v: &Value, at: &str, allowed: &[&str]| {
        let read = match v.as_str().filter(|_| at.ends_with(".if")) {
            Some(c) => expr::contexts(expr::wrapped(c).unwrap_or(c)).unwrap_or_default(), // what doesn't parse is `unsupported-if`
            None => strings(v).into_iter().flat_map(expr::text_contexts).collect(),
        };
        read.into_iter().find(|r| !allowed.contains(&r.as_str())).map(|r| format!("invalid on GitHub: {r} is not allowed in {at}"))
    };
    // a container's or service's own `env` and `credentials` allow more than the rest of it
    let image = |c: &Value, at: &str| match c.as_object() {
        Some(m) => m.iter().find_map(|(k, v)| match k.as_str() {
            "env" => check(v, at, &with(&STEP_CTX)),
            "credentials" => check(v, at, &with(&["secrets", "env"])),
            _ => check(v, at, &MATRIX_CTX),
        }),
        None => check(c, at, &MATRIX_CTX),
    };
    let step = with(&STEP_CTX);
    let step_if: Vec<&str> = step.iter().copied().filter(|c| *c != "secrets").collect();
    let steps = job["steps"].as_array().map_or(&[][..], Vec::as_slice);
    let mut ids: Vec<&str> = vec![];
    check(&wf["env"], "env", &["github", "secrets", "inputs", "vars"])
        .or_else(|| check(&job["if"], "jobs.<job_id>.if", &["github", "needs", "vars", "inputs"]))
        .or_else(|| check(&job["env"], "jobs.<job_id>.env", &with(&["secrets"])))
        .or_else(|| ["runs-on", "timeout-minutes", "continue-on-error"].iter().find_map(|k| check(&job[*k], &format!("jobs.<job_id>.{k}"), &MATRIX_CTX)))
        .or_else(|| check(&job["strategy"], "jobs.<job_id>.strategy", &["github", "needs", "vars", "inputs"]))
        .or_else(|| image(&job["container"], "jobs.<job_id>.container"))
        .or_else(|| job["services"].as_object()?.values().find_map(|s| image(s, "jobs.<job_id>.services")))
        .or_else(|| {
            steps.iter().find_map(|s| {
                let fields = ["env", "with", "name", "run", "timeout-minutes", "continue-on-error", "working-directory"];
                check(&s["if"], "jobs.<job_id>.steps.if", &step_if)
                    .or_else(|| fields.iter().find_map(|k| check(&s[*k], &format!("jobs.<job_id>.steps.{k}"), &step)))
                    .or_else(|| strings(&s["shell"]).iter().any(|t| t.contains("${{")).then(|| "invalid on GitHub: an expression is not allowed in jobs.<job_id>.steps.shell".to_string()))
            })
        })
        .or_else(|| {
            steps.iter().filter_map(|s| s["id"].as_str()).find_map(|id| {
                let twice = ids.iter().any(|i| i.eq_ignore_ascii_case(id));
                ids.push(id);
                twice.then(|| format!("invalid on GitHub: the step id {id} is used twice"))
            })
        })
}

/// `cx` with `raw` (an `env:` map) on top of its env; each value may use `${{ }}` over the env visible at its level,
/// which is `cx`'s. A value that rests on what lkc doesn't know (a missing secret, ...) says why in `unknown_env`, so an
/// `if:` that reads it is unknown too. Missing secrets and vars are noted in `warn`.
fn env_of(raw: &Value, cx: &Ctx, warn: &mut Vec<String>) -> Result<Ctx, String> {
    let mut out = cx.clone();
    for (k, v) in raw.as_object().into_iter().flatten() {
        let mut why = vec![];
        out.env.insert(k.clone(), Value::String(ex(expr::interpolate_known(&expr::text(v), cx, warn, &mut why))?));
        if why.is_empty() {
            out.unknown_env.remove(k);
        } else {
            out.unknown_env.insert(k.clone(), why);
        }
    }
    Ok(out)
}

/// `<what> unknown locally: <fields>`, the fields from `expr`'s notes (`github.event.x is null here`, `secret X missing`).
fn unknown_locally(what: &str, notes: &[String]) -> String {
    format!("{what} unknown locally: {}", notes.iter().map(|n| n.strip_suffix(" is null here").unwrap_or(n)).collect::<Vec<_>>().join(", "))
}

/// A matrix value, which may itself be an expression (`os: ${{ fromJSON(...) }}`). One that reads what lkc doesn't know
/// is `matrix unknown locally: <field>`: GitHub's legs may be others, so none is guessed.
fn resolve(v: &Value, cx: &Ctx) -> Result<Value, String> {
    let Some(s) = v.as_str() else { return Ok(v.clone()) };
    let mut unknown = vec![];
    let v = ex(match expr::wrapped(s) {
        Some(e) => expr::eval_value(e, cx, &mut vec![], &mut unknown),
        None => expr::interpolate_known(s, cx, &mut vec![], &mut unknown).map(Value::String),
    })?;
    if unknown.is_empty() { Ok(v) } else { Err(unknown_locally("matrix", &unknown)) }
}

type Combo = Vec<(String, Value)>;

/// `strategy.matrix` as GitHub expands it: the product of its lists, minus `exclude` (partial matches), then each
/// `include` added to every original entry it does not contradict, or, if it fits none, as an entry of its own.
/// `order` is the source order of the matrix keys, so ids read like GitHub's job names.
fn expand(m: &Value, order: &[String], cx: &Ctx) -> Result<Vec<Combo>, String> {
    let m = resolve(m, cx)?;
    let obj = match &m {
        Value::Null => return Ok(vec![vec![]]),
        Value::Object(o) => o,
        _ => return Err("unsupported-matrix: not a map".into()),
    };
    let mut keys: Vec<&String> = order.iter().filter(|k| obj.contains_key(*k)).collect();
    keys.extend(obj.keys().filter(|k| !order.contains(k)));
    let mut dims: Vec<(String, Vec<Value>)> = vec![];
    let (mut include, mut exclude) = (vec![], vec![]);
    for k in keys {
        let Value::Array(items) = resolve(&obj[k.as_str()], cx)? else { return Err(format!("unsupported-matrix: {k} is not a list")) };
        // yaml::parse reads a multi-key flow map (`{os: x, node: 22}`) as separate strings: a leg dropped for it would go unreported
        let cut_map = items.iter().any(|v| v.as_str().is_some_and(|s| s.starts_with('{')));
        if cut_map || (matches!(k.as_str(), "include" | "exclude") && items.iter().any(|v| !v.is_object())) {
            return Err("unsupported-yaml".into());
        }
        match k.as_str() {
            "include" => include = items,
            "exclude" => exclude = items,
            _ => dims.push((k.clone(), items)),
        }
    }
    let mut combos: Vec<Combo> = if dims.is_empty() { vec![] } else { vec![vec![]] };
    for (k, vals) in &dims {
        combos = combos.iter().flat_map(|c| vals.iter().map(move |v| c.iter().cloned().chain([(k.clone(), v.clone())]).collect())).collect();
    }
    let same = |a: &Value, b: &Value| expr::text(a) == expr::text(b);
    let at = |c: &Combo, k: &str| c.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    combos.retain(|c| !exclude.iter().filter_map(Value::as_object).any(|e| e.iter().all(|(k, v)| at(c, k).is_some_and(|cv| same(&cv, v)))));
    let original = combos.len();
    for inc in include.iter().filter_map(Value::as_object) {
        let fits = |c: &Combo| inc.iter().filter(|(k, _)| dims.iter().any(|d| &d.0 == *k)).all(|(k, v)| at(c, k).is_some_and(|cv| same(&cv, v)));
        let mut hit = false;
        for c in combos[..original].iter_mut().filter(|c| fits(c)) {
            hit = true;
            for (k, v) in inc.iter().filter(|(k, _)| !dims.iter().any(|d| &d.0 == *k)) {
                match c.iter_mut().find(|(n, _)| n == k) {
                    Some(slot) => slot.1 = v.clone(), // added values can be overwritten, original ones cannot
                    None => c.push((k.clone(), v.clone())),
                }
            }
        }
        if !hit {
            combos.push(inc.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
        }
    }
    Ok(combos)
}

/// The `runs-on` of one leg; `Err` is the reason to report, `runs-on unknown locally: <field>` for one that reads what lkc
/// doesn't know.
fn runs_on(job: &Value, cx: &Ctx) -> Result<String, String> {
    let label = |s: &str| {
        let mut unknown = vec![];
        let r = ex(expr::interpolate_known(s, cx, &mut vec![], &mut unknown))?;
        if unknown.is_empty() { Ok(r) } else { Err(unknown_locally("runs-on", &unknown)) }
    };
    match &job["runs-on"] {
        Value::String(s) => label(s),
        Value::Array(a) if a.len() == 1 => label(&expr::text(&a[0])),
        Value::Null => Err(match job["uses"].as_str() {
            Some(u) => format!("unsupported-uses: {u}"), // a reusable workflow
            None => "unsupported-runs-on: none".into(),
        }),
        other => Err(format!("unsupported-runs-on: {}", expr::text(other))),
    }
}

fn health(options: &str) -> Option<String> {
    let rest = &options[options.find("--health-cmd")? + "--health-cmd".len()..];
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
    match rest.chars().next()? {
        q @ ('"' | '\'') => rest[1..].split(q).next().map(str::to_string),
        _ => rest.split_whitespace().next().map(str::to_string),
    }
}

/// Missing secrets and vars in a service's `env` are noted in `warn`, the leg's env warnings, which every `Run` step
/// carries.
fn services(job: &Value, cx: &Ctx, warn: &mut Vec<String>) -> Result<Vec<Service>, String> {
    job["services"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, s)| {
            Ok(Service {
                name: name.clone(),
                image: ex(expr::interpolate(&expr::text(&s["image"]), cx))?,
                env: env_of(&s["env"], cx, warn)?.env,
                health: health(&expr::text(&s["options"])),
            })
        })
        .collect()
}

/// GitHub's command line for a `shell:` value; unset is `bash -e {0}`, an explicit `bash` adds pipefail.
fn shell_cmd(s: Option<&str>) -> String {
    match s.map(str::trim) {
        None | Some("") => "bash -e {0}".into(),
        Some("bash") => "bash --noprofile --norc -eo pipefail {0}".into(),
        Some("sh") => "sh -e {0}".into(),
        Some("python") => "python {0}".into(),
        Some("pwsh") => "pwsh -command \". '{0}'\"".into(),
        Some(c) if c.contains("{0}") => c.into(),
        Some(c) => format!("{c} {{0}}"),
    }
}

/// Steps that do nothing here because the workspace, the image and the caches already cover them.
fn is_noop(uses: &str) -> bool {
    let name = uses.split('@').next().unwrap_or("").to_ascii_lowercase();
    let family = ["actions/checkout", "actions/cache", "actions/upload-artifact", "actions/download-artifact", "dtolnay/rust-toolchain", "actions-rs/toolchain"];
    name.starts_with("actions/setup-") || family.iter().any(|f| name == *f || name.strip_prefix(f).is_some_and(|r| r.starts_with('/')))
}

/// `repo:<version>-bookworm` for a setup action's version; `None` when it can't be mapped to an image tag.
fn image_for(repo: &str, v: &str) -> Option<String> {
    let v = v.trim().trim_start_matches('v');
    let num = v.strip_suffix(".x").or_else(|| v.strip_suffix(".*")).unwrap_or(v);
    if !num.is_empty() && num.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
        return Some(format!("{repo}:{num}-bookworm"));
    }
    match (repo, v) {
        ("node", "lts/*" | "lts") => Some("node:lts-bookworm".into()),
        ("rust", "stable") => Some("rust:bookworm".into()),
        _ => None,
    }
}

/// A setup action's version as text, or `None` when lkc can't read it: an expression it can't evaluate, or one that
/// reads what it doesn't know (here, `cx` is what the steps before may leave: `worst_case`).
fn version(v: &str, cx: &Ctx, warn: &mut Vec<String>) -> Option<String> {
    let mut unknown = vec![];
    expr::interpolate_known(v, cx, warn, &mut unknown).ok().filter(|_| unknown.is_empty())
}

/// What a setup action implies for the image: `Some(Some(image))`, `Some(None)` when it implies one we can't
/// name (an unknown `setup-*`, a version we can't map), `None` for any other step.
fn toolchain(uses: &str, with: &Value, cx: &Ctx) -> Option<Option<String>> {
    let (name, git_ref) = uses.split_once('@').unwrap_or((uses, ""));
    let name = name.to_ascii_lowercase();
    let (repo, key) = match name.as_str() {
        "actions/setup-node" => ("node", "node-version"),
        "actions/setup-python" => ("python", "python-version"),
        "actions/setup-go" => ("golang", "go-version"),
        "dtolnay/rust-toolchain" | "actions-rs/toolchain" => ("rust", "toolchain"),
        n if n.starts_with("actions/setup-") => return Some(None),
        _ => return None,
    };
    let version = match with[key].as_str() {
        Some(v) => version(v, cx, &mut vec![]),
        None if name == "dtolnay/rust-toolchain" => Some(git_ref.to_string()), // its toolchain is its ref: `@stable`, `@1.80`
        None => None,
    };
    Some(version.and_then(|v| image_for(repo, &v)))
}

/// `Step::setup` of a `uses:` step: `None` for any other action, and for a node, python, go or rust setup given no
/// version (it uses what is on PATH). The version is `None` when lkc can't read it (`version`), for a
/// `*-version-file`, and for any version of another `actions/setup-*`. Missing secrets and vars in it are noted in `warn`.
fn pinned(uses: &str, with: &Value, cx: &Ctx, warn: &mut Vec<String>) -> Option<(String, Option<String>)> {
    let (name, git_ref) = uses.split_once('@').unwrap_or((uses, ""));
    let name = name.to_ascii_lowercase();
    let (tool, key) = match name.as_str() {
        "actions/setup-node" => ("node", "node-version"),
        "actions/setup-python" => ("python", "python-version"),
        "actions/setup-go" => ("go", "go-version"),
        "dtolnay/rust-toolchain" | "actions-rs/toolchain" => ("rust", "toolchain"),
        n => return n.strip_prefix("actions/setup-").map(|tool| (tool.to_string(), None)),
    };
    let version = match (&with[key], &with[format!("{key}-file").as_str()]) {
        (Value::String(v), _) => version(v, cx, warn),
        (Value::Null, Value::Null) if name == "dtolnay/rust-toolchain" => Some(git_ref.to_string()), // `@stable`, `@1.80`
        (Value::Null, Value::Null) => return None,
        _ => None,
    };
    Some((tool.into(), version))
}

/// What a step sees besides itself: the env of the workflow and job (in `cx`), and their `defaults.run`.
struct Scope<'a> {
    cx: &'a Ctx,
    warn: &'a [String], // missing secrets and vars in that env and in the job's `if:`
    shell: Option<&'a str>,
    wd: Option<&'a str>,
    actions: &'a [&'static str], // `cond`'s
}

/// What `step_kind` finds besides the kind: the step's own warnings, `Step::taint`, `Step::continue_on_error` and
/// `Step::timeout`.
#[derive(Default)]
struct Found {
    warn: Vec<String>,
    taint: Vec<String>,
    continue_on_error: bool,
    timeout: Option<std::time::Duration>,
}

/// A `run:` step's `continue-on-error` or `timeout-minutes` as text; `Err` when it reads what lkc doesn't know, as
/// whether the step's failure fails the job, or when it times out, is unknown then: `<field> unknown locally (…)`.
fn field(s: &Value, key: &str, cx: &Ctx, warn: &mut Vec<String>) -> Result<Option<String>, String> {
    let Some(t) = s[key].as_str() else { return Ok(None) };
    let mut unknown = vec![];
    let v = ex(expr::interpolate_known(t, cx, warn, &mut unknown))?;
    if unknown.is_empty() { Ok(Some(v.trim().to_string())) } else { Err(format!("{key} unknown locally ({})", unknown.join("; "))) }
}

/// `Err` is the reason to report. The step's own `env:` is in the `env` context of everything it evaluates, its `if:`
/// too, as GitHub's runner merges it. A `run:` step's `continue-on-error` that reads what lkc doesn't know leaves the
/// step out: whether its failure fails the job is unknown.
fn step_kind(s: &Value, sc: &Scope, cx: &Ctx, f: &mut Found) -> Result<StepKind, String> {
    let cx = &env_of(&s["env"], cx, &mut f.warn)?;
    if s["if"].as_str().map(|c| cond(c, cx, &mut f.warn, sc.actions)).transpose()? == Some(false) {
        return Ok(StepKind::Off);
    }
    if let Some(u) = s["uses"].as_str() {
        f.continue_on_error = s["continue-on-error"].as_str().is_some_and(|c| expr::interpolate(c, cx).is_ok_and(|v| v.trim() == "true"));
        return if is_noop(u) { Ok(StepKind::Noop) } else { Err(format!("unsupported-uses: {u}")) };
    }
    let Some(run) = s["run"].as_str() else { return Err("unsupported-step: neither run nor uses".into()) };
    f.continue_on_error = field(s, "continue-on-error", cx, &mut f.warn)?.is_some_and(|c| c == "true");
    // GitHub's runner truncates it to whole minutes; 0 or less, or what isn't a number, is no timeout
    let minutes = field(s, "timeout-minutes", cx, &mut f.warn)?.and_then(|t| t.parse::<f64>().ok()).map(f64::trunc);
    f.timeout = minutes.filter(|m| *m >= 1.0).map(|m| std::time::Duration::from_secs((m.min(1e6) as u64) * 60));
    let env = cx.env.clone();
    let script = ex(expr::interpolate_known(run, cx, &mut f.warn, &mut f.taint))?;
    let wd = match s["working-directory"].as_str().or(sc.wd) {
        Some(w) => Some(ex(expr::interpolate_known(w, cx, &mut f.warn, &mut f.taint))?),
        None => None,
    };
    // its env, every value of which its process gets
    for why in cx.unknown_env.iter().filter(|(k, _)| env.contains_key(*k)).flat_map(|(_, why)| why) {
        add(&mut f.taint, why);
    }
    Ok(StepKind::Run { script, shell: shell_cmd(s["shell"].as_str().or(sc.shell)), wd, env })
}

/// The `steps` context the steps `before` one make when none of them runs: each with an id whose `if:` is false
/// skipped, any other null (an action lkc stands in for, or a step it leaves out: what it gives is unknown).
fn skipped(before: &[Step]) -> Map<String, Value> {
    let entry = |b: &Step| if b.kind == StepKind::Off { json!({"outputs": {}, "outcome": "skipped", "conclusion": "skipped"}) } else { Value::Null };
    before.iter().filter_map(|b| Some((b.id.clone()?, entry(b)))).collect()
}

/// `cx` as the steps `before` one may leave it, for what is read before any of them runs (a setup action's version, as
/// the image is chosen first): after a step that isn't off, an `env` key nothing set may be set (an action may export
/// it) and `steps` is not known yet; after one that may run a script, any `env` key may be set (`$GITHUB_ENV`).
fn worst_case(cx: &Ctx, before: &[Step]) -> Ctx {
    let mut cx = Ctx { steps: Some(skipped(before)), ..cx.clone() };
    let why = "{key} may be set by a step before it";
    if before.iter().any(|b| b.kind != StepKind::Off) {
        (cx.env_open, cx.steps) = (vec![why.into()], None);
    }
    if before.iter().any(|b| matches!(b.kind, StepKind::Run { .. } | StepKind::Late(_) | StepKind::Skip(_))) {
        for k in cx.env.keys() {
            add(cx.unknown_env.entry(k.clone()).or_default(), &why.replace("{key}", &format!("env.{k}")));
        }
    }
    cx
}

/// A step as `step_kind` plans it, or `Late` when a step `before` it isn't off (it may change the `env` and `steps`
/// contexts: `$GITHUB_ENV`, `$GITHUB_OUTPUT`, what an action exports, how it went) and any field of it GitHub evaluates
/// when it gets there reads either: its `if:`, text, `env:`, `with:`, `continue-on-error` or `timeout-minutes`.
fn step(s: &Value, i: usize, line: usize, sc: &Scope, tools: &mut Vec<Option<String>>, before: &[Step]) -> Step {
    let cx = sc.cx;
    let shown = |t: &str| expr::interpolate(t, cx).unwrap_or_else(|_| t.to_string());
    let name = s["name"]
        .as_str()
        .map(shown)
        .or_else(|| s["run"].as_str().map(|r| r.lines().next().unwrap_or("").trim().to_string()))
        .or_else(|| s["uses"].as_str().map(str::to_string))
        .unwrap_or_else(|| format!("step {}", i + 1));
    let reads = |c: Vec<String>| c.iter().any(|c| c == "env" || c == "steps");
    let fields = [s["run"].as_str(), s["working-directory"].as_str().or(sc.wd), s["continue-on-error"].as_str(), s["timeout-minutes"].as_str()];
    let maps = ["env", "with"].into_iter().flat_map(|m| s[m].as_object().into_iter().flatten().filter_map(|(_, v)| v.as_str()));
    let reads_late = s["if"].as_str().is_some_and(|c| reads(expr::contexts(expr::wrapped(c).unwrap_or(c)).unwrap_or_default())) || fields.into_iter().flatten().chain(maps).any(|t| reads(expr::text_contexts(t)));
    let mut f = Found::default();
    let kind = if reads_late && before.iter().any(|b| b.kind != StepKind::Off) {
        StepKind::Late(Box::new(Late { step: s.clone(), cx: cx.clone(), warn: sc.warn.to_vec(), shell: sc.shell.map(str::to_string), wd: sc.wd.map(str::to_string), actions: sc.actions.to_vec() }))
    } else {
        step_kind(s, sc, &Ctx { steps: Some(skipped(before)), ..cx.clone() }, &mut f).unwrap_or_else(StepKind::Skip)
    };
    let setup = match s["uses"].as_str() {
        Some(u) if kind != StepKind::Off => {
            let at = env_of(&s["env"], &worst_case(cx, before), &mut vec![]).unwrap_or_else(|_| cx.clone());
            tools.extend(toolchain(u, &s["with"], &at));
            pinned(u, &s["with"], &at, &mut f.warn)
        }
        _ => None,
    };
    let warnings = merged(&kind, sc.warn, f.warn);
    let env_keys = s["env"].as_object().map_or(vec![], |m| m.keys().cloned().collect());
    Step { name, id: s["id"].as_str().map(str::to_string), env_keys, line, kind, continue_on_error: f.continue_on_error, timeout: f.timeout, warnings, taint: f.taint, setup }
}

/// `w` in `to`, once.
fn add(to: &mut Vec<String>, w: &str) {
    if !to.iter().any(|t| t == w) {
        to.push(w.to_string());
    }
}

/// A step's warnings: the env's (`warn`) when it runs, and its own. A step that runs nothing uses no env, but keeps the
/// secrets and vars that made it what it is (its `env:`, `if:`, `with:`).
fn merged(kind: &StepKind, warn: &[String], own: Vec<String>) -> Vec<String> {
    let mut out = if matches!(kind, StepKind::Run { .. } | StepKind::Late(_)) { warn.to_vec() } else { vec![] };
    for w in own {
        if !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

/// What the steps of a leg hand on to the next, as `ci_steps::run` sees them run: the `env` and `steps` contexts.
#[derive(Debug, Default)]
pub struct SoFar {
    /// what `$GITHUB_ENV` carried
    pub env: std::collections::BTreeMap<String, String>,
    /// `Ctx::env_open`: why a key nothing here set may be set on GitHub
    pub open: Vec<String>,
    /// why every `env` value is unknown, set or not: a step ran on what lkc doesn't know, so what it set through
    /// `$GITHUB_ENV` may be anything on GitHub, and so may what every step after it does
    pub taint: Vec<String>,
    /// the `steps` context
    pub steps: Map<String, Value>,
    /// `Ctx::unknown_steps`
    pub unknown_steps: std::collections::BTreeMap<String, Vec<String>>,
}

/// A `Late` step once it is reached: planned as `step_kind` plans any step, with the `env` context it really gets (the
/// workflow's and job's env, what `$GITHUB_ENV` carried over it, then its own) and the `steps` context so far. A key
/// nothing set is null for sure, unless `so_far` says why it may not be. Any other step as it is.
pub fn plan_late(s: &Step, so_far: &SoFar) -> Step {
    let StepKind::Late(l) = &s.kind else { return s.clone() };
    let mut cx = l.cx.clone();
    for (k, v) in &so_far.env {
        cx.env.insert(k.clone(), v.clone().into());
        cx.unknown_env.remove(k);
    }
    for k in cx.env.keys().filter(|_| !so_far.taint.is_empty()) {
        so_far.taint.iter().for_each(|w| add(cx.unknown_env.entry(k.clone()).or_default(), w));
    }
    cx.env_open = so_far.open.iter().chain(&so_far.taint).cloned().collect();
    (cx.steps, cx.unknown_steps) = (Some(so_far.steps.clone()), so_far.unknown_steps.clone());
    let sc = Scope { cx: &cx, warn: &l.warn, shell: l.shell.as_deref(), wd: l.wd.as_deref(), actions: &l.actions };
    let mut f = Found::default();
    let kind = step_kind(&l.step, &sc, &cx, &mut f).unwrap_or_else(StepKind::Skip);
    Step { warnings: merged(&kind, &l.warn, f.warn), kind, taint: f.taint, continue_on_error: f.continue_on_error, timeout: f.timeout, ..s.clone() }
}

struct Planner<'a> {
    workflow: &'a str,
    wf: Value,
    ls: Vec<Ln<'a>>,
    dockerfiles: &'a [String],
    ctx: &'a Ctx,
    actions: Vec<&'static str>,
}

impl Planner<'_> {
    /// The legs of one job: none when its `if:` is false, one `NotRun` leg when its `if:` or matrix can't be evaluated or
    /// GitHub rejects an `if:` of it. A job dropped by an `if:` that read empty vars says so in `notes`: no leg carries
    /// those warnings.
    fn job(&self, name: &str, idx: Option<usize>, notes: &mut Vec<String>) -> Vec<Leg> {
        let job = &self.wf["jobs"][name];
        let mut base = Leg::new(self.workflow, name, idx.map_or(0, |i| self.ls[i].no));
        // the line scan and the parse disagree (a job the parse lacks, steps it counts otherwise): one of them misread
        // the file, and a plan from it could miss what GitHub runs
        let steps = job["steps"].as_array().map_or(0, Vec::len);
        if !job.is_object() || idx.is_some_and(|i| steps_at(&self.ls, i).len() != steps) {
            return vec![base.not_run("unsupported-yaml")];
        }
        base.needs = needs_of(job);
        base.github = self.ctx.github.clone();
        base.timeout_min = job["timeout-minutes"].as_str().and_then(|t| t.trim().parse().ok()).unwrap_or(15);
        base.runs_on = job["runs-on"].as_str().unwrap_or("").to_string();
        if let Some(r) = invalid(&self.wf, job) {
            return vec![base.not_run(r)];
        }
        let mut warn = vec![]; // what the job's `if:` read empty, carried by its run steps
        let unknown = match job["if"].as_str().map(|c| cond(c, self.ctx, &mut warn, &self.actions)) {
            None | Some(Ok(true)) => None,
            Some(Ok(false)) => {
                if !warn.is_empty() {
                    notes.push(format!("{}: job {name} is skipped, its if: false; {}", self.workflow, warn.join(", ")));
                }
                return vec![];
            }
            Some(Err(r)) if r.starts_with("unsupported-if") => return vec![base.not_run(r)],
            // GitHub may run it: planned as it would run, steps and warnings kept, but not run here
            Some(Err(r)) => Some(r),
        };
        let order = idx.map(|i| matrix_keys(&self.ls, i)).unwrap_or_default();
        match expand(&job["strategy"]["matrix"], &order, self.ctx) {
            Ok(combos) => combos
                .into_iter()
                .map(|c| self.leg(base.clone(), job, idx, c, &warn))
                .map(|l| match &unknown {
                    Some(r) if matches!(l.at, Where::Docker | Where::Native) => l.not_run(r.clone()),
                    _ => l,
                })
                .collect(),
            Err(reason) => vec![base.not_run(reason)],
        }
    }

    fn leg(&self, mut leg: Leg, job: &Value, idx: Option<usize>, combo: Combo, warn: &[String]) -> Leg {
        leg.id = combo.iter().fold(leg.job.clone(), |id, (_, v)| format!("{id}-{}", expr::text(v)));
        leg.matrix = combo.into_iter().collect();
        let mut cx = self.ctx.clone();
        cx.matrix = leg.matrix.clone();
        leg.runs_on = match runs_on(job, &cx) {
            Ok(r) => r,
            Err(reason) => return leg.not_run(reason),
        };
        let lower = leg.runs_on.to_ascii_lowercase();
        let (at, os) = if lower.starts_with("ubuntu-") {
            (Where::Docker, "Linux")
        } else if lower.starts_with("macos-") {
            (Where::Native, "macOS")
        } else if lower.starts_with("windows-") {
            (Where::GithubOnly, "Windows")
        } else {
            let reason = format!("unsupported-runs-on: {}", leg.runs_on);
            return leg.not_run(reason);
        };
        leg.at = at;
        cx.runner.insert("os".into(), os.into());
        if at == Where::Native {
            cx.github.insert("workspace".into(), NATIVE_WS.into());
        }
        if at != Where::GithubOnly {
            if let Err(reason) = self.plan_steps(&mut leg, job, idx, &cx, warn) {
                leg.services.clear();
                leg.steps.clear();
                return leg.not_run(reason);
            }
        }
        // the job's own `continue-on-error`, per leg (`${{ matrix.experimental }}`)
        leg.continue_on_error = job["continue-on-error"].as_str().is_some_and(|c| expr::interpolate(c, &cx).is_ok_and(|v| v.trim() == "true"));
        leg
    }

    /// Env, services, steps and (for Docker) the image of one leg. `Err` is the reason the whole leg is left out. `warn`
    /// is what the job's `if:` read empty.
    fn plan_steps(&self, leg: &mut Leg, job: &Value, idx: Option<usize>, cx: &Ctx, warn: &[String]) -> Result<(), String> {
        let mut env_warn = warn.to_vec();
        let env = env_of(&job["env"], &env_of(&self.wf["env"], cx, &mut env_warn)?, &mut env_warn)?;
        let docker = leg.at == Where::Docker;
        let services = services(job, cx, &mut env_warn)?; // on a native leg, only for run_native to refuse it
        let dflt = |k: &str| job["defaults"]["run"][k].as_str().or_else(|| self.wf["defaults"]["run"][k].as_str());
        let sc = Scope { cx: &env, warn: &env_warn, shell: dflt("shell"), wd: dflt("working-directory"), actions: &self.actions };
        let lines = idx.map(|i| steps_at(&self.ls, i)).unwrap_or_default();
        let (mut tools, job_line) = (vec![], leg.job_line);
        let mut steps: Vec<Step> = vec![];
        for (i, s) in job["steps"].as_array().into_iter().flatten().enumerate() {
            let planned = step(s, i, lines.get(i).copied().unwrap_or(job_line), &sc, &mut tools, &steps);
            steps.push(planned);
        }
        leg.services = services;
        leg.steps = steps;
        if !docker {
            return Ok(());
        }
        if self.dockerfiles.contains(&leg.job) {
            leg.dockerfile = Some(format!(".looka/ci/{}.Dockerfile", leg.job));
            return Ok(());
        }
        tools.sort();
        tools.dedup();
        // a `container:` job runs in an image of its own, which we don't map either
        let image = match tools.as_slice() {
            _ if !job["container"].is_null() => None,
            [] => Some("buildpack-deps:bookworm".to_string()),
            [one] => one.clone(),
            _ => None,
        };
        match image {
            Some(i) => leg.image = Some(i),
            None => {
                leg.at = Where::NotRun;
                leg.reason = Some("needs-image".into());
            }
        }
        Ok(())
    }
}

/// The legs of one workflow as a pull request runs it, jobs in `needs:` order. `workflow` is the file's path;
/// `dockerfiles` names the jobs that have a `.looka/ci/<job>.Dockerfile` at the rev.
#[allow(dead_code)] // `plan` takes the notes too; tests plan one workflow
pub fn legs(workflow: &str, src: &str, dockerfiles: &[String], ctx: &Ctx) -> Vec<Leg> {
    legs_noted(workflow, src, dockerfiles, ctx, &mut vec![])
}

/// `legs`, with a note in `notes` for each job dropped by an `if:` that read empty vars.
fn legs_noted(workflow: &str, src: &str, dockerfiles: &[String], ctx: &Ctx, notes: &mut Vec<String>) -> Vec<Leg> {
    let wf = yaml::parse(src);
    let on = &wf["on"];
    let actions = pr_actions(on);
    if !on.is_null() && actions.is_empty() {
        return vec![];
    }
    if on.is_null() || !wf["jobs"].is_object() || has_anchors(src) {
        let mut stub = Leg::new(workflow, "*", 0);
        stub.id = Path::new(workflow).file_stem().map_or("*".into(), |s| s.to_string_lossy().into_owned());
        return vec![stub.not_run("unsupported-yaml")];
    }
    let ls = scan(src);
    let found = jobs_at(&ls);
    // jobs the scan missed (flow style, odd quoting) follow the ones it found; one it found that the parse lacks is
    // planned as `unsupported-yaml`
    let mut names: Vec<String> = found.iter().map(|(n, _)| n.clone()).collect();
    let rest: Vec<String> = wf["jobs"].as_object().into_iter().flatten().map(|(n, _)| n.clone()).filter(|n| !names.contains(n)).collect();
    names.extend(rest);
    let planner = Planner { workflow, ls, dockerfiles, ctx, wf, actions };
    let names = in_needs_order(names, &planner.wf["jobs"]);
    let (mut out, mut off) = (vec![], vec![]); // `off`: the jobs GitHub skips
    for n in &names {
        let job = &planner.wf["jobs"][n.as_str()];
        // a job that needs a skipped one is skipped (GitHub's implicit `success()`), unless its own `if:` says otherwise
        // with a status function (`always()`), which lkc can't evaluate: that one is planned, as not-run. Only a job
        // whose `if:` is false for sure is skipped: one false only here (`if: unknown locally`) is planned, not run. One
        // GitHub rejects is planned too, as not-run: GitHub rejects the whole file.
        let unsupported = |c: &str| cond(c, ctx, &mut vec![], &planner.actions).is_err_and(|r| r.starts_with("unsupported-if"));
        let skipped = needs_of(job).iter().any(|d| off.contains(&d)) && !job["if"].as_str().is_some_and(unsupported) && invalid(&planner.wf, job).is_none();
        let legs = if skipped { vec![] } else { planner.job(n, found.iter().find(|(f, _)| f == n).map(|f| f.1), notes) };
        if legs.is_empty() {
            off.push(n);
        }
        out.extend(legs);
    }
    out
}

// ---- reading a rev ----

pub fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let o = Command::new("git").arg("-C").arg(root).args(args).output().map_err(|e| format!("git: {e}"))?;
    if o.status.success() {
        Ok(o.stdout)
    } else {
        Err(format!("git {}: {}", args[0], String::from_utf8_lossy(&o.stderr).trim()))
    }
}

pub fn git_line(root: &Path, args: &[&str]) -> Result<String, String> {
    git(root, args).map(|o| String::from_utf8_lossy(&o).trim().to_string())
}

/// Regular files directly under `dir` (from the repo root, wherever `root` is inside it) at `sha`, not symlinks, trees
/// or submodules, as repo-relative paths.
fn ls_tree(root: &Path, sha: &str, dir: &str) -> Result<Vec<String>, String> {
    let out = git(root, &["ls-tree", "-z", "--full-tree", sha, &format!("{dir}/")])?;
    Ok(String::from_utf8_lossy(&out).split('\0').filter_map(|e| e.split_once('\t').filter(|(meta, _)| meta.starts_with("100")).map(|(_, name)| name.to_string())).collect())
}

/// `owner/name` of an origin URL (`git@host:owner/name.git`, `https://host/owner/name`), or "".
pub fn repo_slug(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    let u = u.strip_suffix(".git").unwrap_or(u);
    match u.rsplit(['/', ':']).take(2).collect::<Vec<_>>().as_slice() {
        [name, owner] if !name.is_empty() && !owner.is_empty() => format!("{owner}/{name}"),
        _ => String::new(),
    }
}

/// `user:` of github.com in gh's `hosts.yml`: the login gh is signed in as, or "". Nothing else of the file is used.
fn gh_user(hosts: &str) -> String {
    yaml::parse(hosts)["github.com"]["user"].as_str().unwrap_or("").to_string()
}

/// The login of `gh` on this host, from its `hosts.yml` (`$GH_CONFIG_DIR`, `$XDG_CONFIG_HOME/gh` or `~/.config/gh`, as
/// gh looks for it), or "". A local read of the login, never a token.
fn gh_login() -> String {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    let dir = var("GH_CONFIG_DIR").or_else(|| var("XDG_CONFIG_HOME").map(|x| x.join("gh"))).or_else(|| var("HOME").map(|h| h.join(".config/gh")));
    dir.and_then(|d| std::fs::read_to_string(d.join("hosts.yml")).ok()).map_or(String::new(), |t| gh_user(&t))
}

/// Whether a workflow's text reads what only GitHub's API says of the repository: `github.event.repository.private`
/// or `.visibility`, or `github.repository_visibility`.
// ponytail: a text match, so a comment asks gh too and the whole `github.event.repository` object read as text lacks them
fn reads_visibility(src: &str) -> bool {
    let s = src.to_ascii_lowercase();
    ["repository.private", "repository.visibility", "repository_visibility"].iter().any(|k| s.contains(k))
}

/// Plans every workflow under `.github/workflows` as it is at `rev`, read with `git ls-tree` and `git show`, never
/// from the working tree: the uncommitted edits are not what a push sends. `repo` gives what GitHub's API says of the
/// repository (`private`, `visibility`), for `github.event.repository` and `github.repository_visibility`; it is asked
/// only when a workflow reads them (`reads_visibility`). `notes` gets what no leg can carry (`legs`).
pub fn plan(root: &Path, rev: &str, secrets: &Map<String, Value>, vars: &Map<String, Value>, repo: impl FnOnce() -> Map<String, Value>, notes: &mut Vec<String>) -> Result<Vec<Leg>, String> {
    if rev.is_empty() || rev.starts_with('-') {
        return Err(format!("{rev}: not a revision"));
    }
    let sha = git_line(root, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")]).map_err(|_| format!("{rev}: not a commit in {}", root.display()))?;
    let dockerfiles: Vec<String> = ls_tree(root, &sha, ".looka/ci")?.iter().filter_map(|p| p.strip_prefix(".looka/ci/")?.strip_suffix(".Dockerfile")).map(str::to_string).collect();
    let slug = git_line(root, &["config", "--get", "remote.origin.url"]).map(|u| repo_slug(&u)).unwrap_or_default();
    // the PR's branch: the checked-out one when `rev` is its tip, else the one branch whose tip `rev` is
    let checked_out = || git_line(root, &["symbolic-ref", "-q", "--short", "HEAD"]).ok().filter(|_| git_line(root, &["rev-parse", "HEAD"]).is_ok_and(|h| h == sha));
    let only = || git_line(root, &["for-each-ref", "--points-at", &sha, "--format=%(refname:short)", "refs/heads/"]).ok().filter(|b| !b.is_empty() && !b.contains('\n'));
    let head_ref = checked_out().or_else(only).unwrap_or_default();
    // the PR's base: the repo's default branch, as `origin/HEAD` has it
    let base_ref = git_line(root, &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"]).ok().and_then(|r| r.strip_prefix("origin/").map(str::to_string)).unwrap_or_default();
    let mut ctx = Ctx { vars: vars.clone(), ..pr_ctx(&sha, &slug, &head_ref, &base_ref, &gh_login(), secrets.clone()) };
    let mut srcs = vec![];
    for path in ls_tree(root, &sha, ".github/workflows")?.into_iter().filter(|p| p.ends_with(".yml") || p.ends_with(".yaml")) {
        let src = git(root, &["show", &format!("{sha}:{path}")])?;
        srcs.push((path, String::from_utf8_lossy(&src).into_owned()));
    }
    if srcs.iter().any(|(_, s)| reads_visibility(s)) {
        let repo = repo();
        if let Some(v) = repo.get("visibility") {
            ctx.github.insert("repository_visibility".into(), v.clone());
        }
        if let Some(Value::Object(r)) = ctx.github.get_mut("event").and_then(|e| e.get_mut("repository")) {
            r.extend(repo);
        }
    }
    Ok(srcs.iter().flat_map(|(path, src)| legs_noted(path, src, &dockerfiles, &ctx, notes)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::Command;

    const PUSH_ONLY: &str = include_str!("../fixtures/ci-plan/push-only.yml");
    const PR: &str = include_str!("../fixtures/ci-plan/pr.yml");
    const IF: &str = include_str!("../fixtures/ci-plan/if.yml");
    const MATRIX: &str = include_str!("../fixtures/ci-plan/matrix.yml");
    const FROMJSON: &str = include_str!("../fixtures/ci-plan/fromjson.yml");
    const IMAGE: &str = include_str!("../fixtures/ci-plan/image.yml");
    const STEPS: &str = include_str!("../fixtures/ci-plan/steps.yml");
    const ENV: &str = include_str!("../fixtures/ci-plan/env.yml");
    const ANCHORS: &str = include_str!("../fixtures/ci-plan/anchors.yml");
    const NEEDS: &str = include_str!("../fixtures/ci-plan/needs.yml");
    const FIELDS: &str = include_str!("../fixtures/ci-plan/fields.yml");
    const FLOWMAP: &str = include_str!("../fixtures/ci-plan/flowmap.yml");

    fn plan_of(src: &str) -> Vec<Leg> {
        let mut secrets = Map::new();
        secrets.insert("NPM_TOKEN".into(), json!("tok"));
        legs(".github/workflows/ci.yml", src, &[], &pr_ctx("abc123", "acme/app", "feature", "main", "", secrets))
    }

    /// A step's kind once reached with nothing in `$GITHUB_ENV` and no `steps` so far: a `Late` one is planned then.
    fn reached(s: &Step) -> StepKind {
        plan_late(s, &SoFar::default()).kind
    }

    fn job<'a>(l: &'a [Leg], name: &str) -> &'a Leg {
        l.iter().find(|l| l.job == name).unwrap_or_else(|| panic!("no leg for job {name}"))
    }

    #[test]
    fn only_pull_request_workflows_run() {
        assert!(plan_of(PUSH_ONLY).is_empty());
        let l = plan_of(PR);
        assert_eq!(l.len(), 1);
        assert_eq!((l[0].id.as_str(), l[0].job.as_str(), l[0].job_line), ("test", "test", 7));
        assert_eq!(l[0].workflow, ".github/workflows/ci.yml");
        assert_eq!((l[0].at, l[0].runs_on.as_str(), l[0].timeout_min), (Where::Docker, "ubuntu-latest", 15));
    }

    /// A PR push runs a workflow only for the `opened`, `synchronize` or `reopened` types (GitHub's default when there
    /// is no `types:`); a `types: [closed]` teardown doesn't run.
    #[test]
    fn pull_request_types_decide_whether_a_workflow_runs() {
        let wf = |on: &str| plan_of(&format!("on:\n  pull_request:\n{on}jobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: a\n"));
        assert!(wf("    types: [closed]\n").is_empty(), "a teardown workflow");
        assert!(wf("    types: closed\n").is_empty());
        assert_eq!(wf("    types: [opened, labeled]\n").len(), 1);
        assert_eq!(wf("    types:\n      - synchronize\n").len(), 1);
        assert_eq!(wf("    branches: [main]\n").len(), 1, "no types: the default ones");
        assert_eq!(wf("").len(), 1);
    }

    #[test]
    fn if_is_evaluated_as_a_pull_request() {
        let l = plan_of(IF);
        assert_eq!(l.iter().map(|l| l.job.as_str()).collect::<Vec<_>>(), ["pr-only", "lighthouse"], "push-only is left out");
        assert_eq!(l[0].at, Where::Docker);
        assert_eq!(l[1].at, Where::NotRun);
        assert_eq!(l[1].reason.as_deref(), Some("unsupported-if: hashFiles"));
    }

    #[test]
    fn matrix_expands_with_include_and_exclude() {
        let l = plan_of(MATRIX);
        assert_eq!(l.len(), 5);
        let win: Vec<_> = l.iter().filter(|l| l.matrix["os"] == "windows-latest").collect();
        assert_eq!(win.len(), 2);
        assert!(win.iter().all(|l| l.at == Where::GithubOnly && l.runs_on == "windows-latest"));
        let mac: Vec<_> = l.iter().filter(|l| l.matrix["os"] == "macos-latest").collect();
        assert_eq!((mac.len(), mac[0].at, &mac[0].matrix["node"]), (1, Where::Native, &json!("22")), "macos 20 is excluded");
        let u22 = l.iter().find(|l| l.matrix["os"] == "ubuntu-latest" && l.matrix["node"] == "22").unwrap();
        assert_eq!(u22.matrix["extra"], "x");
        assert_eq!(u22.id, "test-ubuntu-latest-22-x");
        let u20 = l.iter().find(|l| l.matrix["os"] == "ubuntu-latest" && l.matrix["node"] == "20").unwrap();
        assert!(u20.matrix.get("extra").is_none());
        assert_eq!(u20.id, "test-ubuntu-latest-20");
        assert_eq!(u20.at, Where::Docker);
    }

    /// `plan_of` with `github.event.repository.private` known.
    fn plan_private(src: &str, private: bool) -> Vec<Leg> {
        let mut cx = pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new());
        cx.github.get_mut("event").unwrap()["repository"]["private"] = private.into();
        legs(".github/workflows/ci.yml", src, &[], &cx)
    }

    #[test]
    fn matrix_from_a_fromjson_expression() {
        let l = plan_private(FROMJSON, false);
        let got: Vec<_> = l.iter().map(|l| (l.matrix["os"].as_str().unwrap(), l.at)).collect();
        assert_eq!(got, [("ubuntu-latest", Where::Docker), ("windows-latest", Where::GithubOnly), ("macos-latest", Where::Native)]);
    }

    /// A matrix (`include`/`exclude` too) or `runs-on` whose expression reads what lkc doesn't know can't be planned:
    /// GitHub's legs may be others. The job is not run, naming the field. Known, the visibility matrix plans what GitHub
    /// does: ubuntu alone for a private repo.
    #[test]
    fn a_matrix_or_runs_on_that_reads_an_unknown_value_is_not_run() {
        let at = |l: &[Leg]| l.iter().map(|l| (l.id.clone(), l.at, l.reason.clone())).collect::<Vec<_>>();
        let not_run = |what: &str, field: &str| vec![("test".to_string(), Where::NotRun, Some(format!("{what} unknown locally: {field}")))];
        assert_eq!(at(&plan_of(FROMJSON)), not_run("matrix", "github.event.repository.private"));
        assert_eq!(at(&plan_private(FROMJSON, true)), [("test-ubuntu-latest".to_string(), Where::Docker, None)]);
        let include = "on: pull_request\njobs:\n  test:\n    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n        include: ${{ fromJSON(github.event.pull_request.title && '[{\"os\":\"macos-latest\"}]' || '[]') }}\n    steps:\n      - run: hi\n";
        assert_eq!(at(&plan_of(include)), not_run("matrix", "github.event.pull_request.title"));
        let runs_on = "on: pull_request\njobs:\n  test:\n    runs-on: ${{ github.event.pull_request.title && 'macos-latest' || 'ubuntu-latest' }}\n    steps:\n      - run: hi\n";
        assert_eq!(at(&plan_of(runs_on)), not_run("runs-on", "github.event.pull_request.title"));
    }

    /// An unknown value in `run:`, `env:`, `working-directory:` or `with:` text is still substituted (`''`, as before),
    /// and the step says so. An `if:` that reads one adds nothing: it is unknown itself, or decided without it.
    #[test]
    fn an_unknown_value_substituted_in_text_warns_on_the_step() {
        let src = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      PR: ${{ github.event.number }}\n    steps:\n      - run: echo ${{ github.event.pull_request.title }} ${{ github.sha }}\n      - env:\n          ACTION: ${{ github.event.action || 'none' }}\n        working-directory: ${{ github.head_ref }}\n        run: echo\n      - uses: actions/setup-node@v4\n        with:\n          node-version: ${{ github.event.pull_request.base.sha }}\n      - if: github.event.number == 1 || true\n        run: echo ${{ secrets.NOPE }}\n";
        let l = legs(".github/workflows/ci.yml", src, &[], &pr_ctx("abc123", "acme/app", "", "main", "", Map::new()));
        let sub = |p: &str| format!("{p} is unknown here; substituted ''");
        let w: Vec<_> = l[0].steps.iter().map(|s| s.warnings.clone()).collect();
        assert_eq!(
            w,
            [
                vec![sub("github.event.number"), sub("github.event.pull_request.title")],
                vec![sub("github.event.number"), sub("github.event.action"), sub("github.head_ref")],
                vec![sub("github.event.pull_request.base.sha")],
                vec![sub("github.event.number"), "secret NOPE was empty".to_string()],
            ]
        );
        let StepKind::Run { script, env, .. } = &l[0].steps[0].kind else { panic!("{:?}", l[0].steps[0]) };
        assert_eq!((script.as_str(), &env["PR"]), ("echo  abc123", &json!("")), "still substituted");
    }

    #[test]
    fn image_comes_from_the_setup_action() {
        let l = plan_of(IMAGE);
        assert_eq!(job(&l, "node").image.as_deref(), Some("node:22-bookworm"));
        assert_eq!(job(&l, "plain").image.as_deref(), Some("buildpack-deps:bookworm"));
        let two = job(&l, "two");
        assert_eq!((two.at, two.reason.as_deref()), (Where::NotRun, Some("needs-image")));
        let l = legs(".github/workflows/ci.yml", IMAGE, &["two".to_string()], &pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new()));
        let two = job(&l, "two");
        assert_eq!((two.at, two.reason.as_deref()), (Where::Docker, None));
        assert_eq!(two.dockerfile.as_deref(), Some(".looka/ci/two.Dockerfile"));
        assert_eq!(two.image, None);
        assert_eq!(job(&l, "plain").dockerfile, None);
    }

    #[test]
    fn steps_map_to_run_noop_or_skip() {
        let l = plan_of(STEPS);
        let k: Vec<_> = l[0].steps.iter().map(|s| s.kind.clone()).collect();
        assert_eq!(k[0], StepKind::Noop);
        assert_eq!(k[1], StepKind::Noop);
        assert_eq!(k[2], StepKind::Skip("unsupported-uses: foo/bar@v1".into()));
        assert_eq!(reached(&l[0].steps[3]), StepKind::Run { script: "echo ".into(), shell: "bash -e {0}".into(), wd: None, env: Map::new() }, "no step has the id x: null");
        assert_eq!(k[4], StepKind::Run { script: "echo hi".into(), shell: "sh -e {0}".into(), wd: None, env: Map::new() });
        assert_eq!(l[0].steps[2].line, 12);
        assert_eq!(l[0].steps[0].name, "actions/checkout@v4");
        assert_eq!(l[0].steps[4].name, "echo hi");
    }

    #[test]
    fn env_working_directory_services_and_step_conditions() {
        let l = plan_of(ENV);
        let t = &l[0];
        assert_eq!(t.timeout_min, 20);
        assert_eq!(t.services.len(), 1);
        let pg = &t.services[0];
        assert_eq!((pg.name.as_str(), pg.image.as_str(), pg.health.as_deref()), ("postgres", "postgres:16", Some("pg_isready -U postgres")));
        assert_eq!(pg.env["POSTGRES_PASSWORD"], "pw");
        let StepKind::Run { script, shell, wd, env } = &t.steps[0].kind else { panic!("{:?}", t.steps[0]) };
        assert_eq!((script.as_str(), shell.as_str(), wd.as_deref()), ("echo $LEVEL pull_request", "bash -e {0}", Some("app")));
        assert_eq!(*env, json!({"LEVEL": "step", "ONLY_WF": "pull_request", "TOKEN": "tok"}).as_object().unwrap().clone(), "workflow, then job, then step");
        let StepKind::Run { wd, env, .. } = &t.steps[1].kind else { panic!() };
        assert_eq!((wd.as_deref(), &env["LEVEL"]), (Some("sub"), &json!("job")));
        assert!(t.steps[1].continue_on_error && !t.steps[0].continue_on_error);
        assert_eq!(t.steps[2].kind, StepKind::Off, "if: is false for a pull request");
        assert_eq!(t.steps[3].kind, StepKind::Skip("unsupported-if: always".into()));
    }

    #[test]
    fn yaml_the_parser_cannot_represent_is_not_planned() {
        let l = plan_of(ANCHORS);
        assert_eq!(l.len(), 1);
        assert_eq!((l[0].at, l[0].reason.as_deref()), (Where::NotRun, Some("unsupported-yaml")));
        assert_eq!(l[0].id, "ci");
    }

    /// GitHub skips a job whose `if:` is false, and every job that needs it, all the way down; a dependent whose own
    /// `if:` could override that (`always()`) is reported, as lkc can't evaluate it.
    #[test]
    fn dependents_of_a_job_github_skips_are_skipped_too() {
        let job = |name: &str, extra: &str| format!("  {name}:\n{extra}    runs-on: ubuntu-latest\n    steps:\n      - run: echo {name}\n");
        let src = ["on: pull_request\njobs:\n".to_string(), job("pushonly", "    if: github.event_name == 'push'\n"), job("c", "    needs: [pushonly]\n"), job("d", "    needs: c\n"), job("e", "    needs: pushonly\n    if: always()\n"), job("f", "    needs: [other, pushonly]\n    if: github.event_name == 'pull_request'\n"), job("other", ""), job("g", "    needs: other\n")].concat();
        let l = plan_of(&src);
        let got: Vec<_> = l.iter().map(|l| (l.job.as_str(), l.at, l.reason.as_deref())).collect();
        assert_eq!(got, [("e", Where::NotRun, Some("unsupported-if: always")), ("other", Where::Docker, None), ("g", Where::Docker, None)]);
    }

    #[test]
    fn jobs_come_in_needs_order_and_odd_runners_are_reported() {
        let l = plan_of(NEEDS);
        assert_eq!(l.iter().map(|l| l.job.as_str()).collect::<Vec<_>>(), ["lint", "build", "deploy"]);
        assert_eq!(l[0].reason.as_deref(), Some("unsupported-runs-on: self-hosted"));
        assert_eq!(l[0].at, Where::NotRun);
        assert_eq!(l[2].needs, ["build", "lint"]);
    }

    #[test]
    fn unknown_github_and_runner_fields_skip_the_step() {
        let s = &plan_of(FIELDS)[0].steps;
        assert_eq!(s[0].kind, StepKind::Skip("unsupported-expression: github.token".into()));
        assert_eq!(s[1].kind, StepKind::Skip("unsupported-expression: runner.temp".into()));
        let StepKind::Run { script, .. } = &s[2].kind else { panic!("{:?}", s[2]) };
        assert_eq!(script, "echo \"[]\"", "github.event.* stays null");
    }

    #[test]
    fn missing_secrets_warn_on_the_step_that_uses_them() {
        let s = &plan_of(FIELDS)[0].steps;
        let StepKind::Run { script, .. } = &s[3].kind else { panic!("{:?}", s[3]) };
        assert_eq!(script, "test -z \"\"", "the empty substitution is kept");
        assert_eq!(s[3].warnings, ["secret NOPE was empty"]);
        assert!(s[4].warnings.is_empty(), "NPM_TOKEN is provided");
        assert_eq!(s[5].warnings, ["secret NOPE was empty"], "once per secret");
        assert_eq!(s[6].warnings, ["secret STEP_LEVEL was empty"], "step env counts");
        assert!(s[0].warnings.is_empty() && s[1].warnings.is_empty(), "a skipped step runs nothing");
        let l = plan_of("name: CI\non: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      TOK: ${{ secrets.JOBTOK }}\n    steps:\n      - run: a\n      - uses: foo/bar@v1\n      - run: b\n");
        let w: Vec<_> = l[0].steps.iter().map(|s| s.warnings.clone()).collect();
        assert_eq!(w, [vec!["secret JOBTOK was empty"], vec![], vec!["secret JOBTOK was empty"]], "job env reaches every run step");
    }

    /// The final review's M4 repro: a job whose `if:` compares a `github.event.pull_request` field lkc fills (a local push
    /// is a same-repo PR) runs, and so do the jobs that need it.
    #[test]
    fn a_same_repo_pull_request_is_what_github_event_says() {
        let src = "on: pull_request\njobs:\n  preview:\n    if: github.event.pull_request.head.repo.full_name == github.repository && github.event.pull_request.base.repo.full_name == github.repository && !github.event.pull_request.head.repo.fork\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ${{ github.event.pull_request.head.ref }} ${{ github.event.pull_request.base.ref }} ${{ github.event.pull_request.head.sha }}\n  e2e:\n    needs: preview\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n  unit:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n";
        let l = plan_of(src);
        assert_eq!(l.iter().map(|l| (l.job.as_str(), l.at)).collect::<Vec<_>>(), [("preview", Where::Docker), ("e2e", Where::Docker), ("unit", Where::Docker)]);
        let StepKind::Run { script, .. } = &l[0].steps[0].kind else { panic!("{:?}", l[0].steps[0]) };
        assert_eq!(script, "echo feature main abc123");
    }

    /// The round-3 regressions: gates that are deterministic on GitHub for a push to an open, same-repo, ready PR are
    /// deterministic here. A push is `synchronize`, but the run stands for each action the workflow's `types:` allow
    /// (opened, synchronize, reopened): an `if:` true for some and false for others is unknown, not dropped.
    #[test]
    fn a_ready_same_repo_pull_request_decides_the_common_gates() {
        let job = |name: &str, cond: &str| format!("  {name}:\n    if: {cond}\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo {name}\n");
        let jobs = [
            job("closed", "github.event.action == 'closed'"),
            job("not_closed", "github.event.action != 'closed'"),
            job("opened", "github.event.action == 'opened'"),
            job("fork_guard", "github.event.pull_request.head.repo.full_name == github.event.repository.full_name"),
            job("draft", "github.event.pull_request.draft == true"),
            job("ready", "${{ !github.event.pull_request.draft }}"),
            job("merged", "github.event.pull_request.merged == true"),
            job("bot", "github.event.sender.type == 'Bot' || github.event.pull_request.user.type == 'Bot'"),
            job("deploy", "contains(github.event.head_commit.message, '[deploy]')"),
            job("debug", "github.event.inputs.debug == 'true'"),
            job("labeled", "github.event.label.name == 'e2e'"),
            job("open", "github.event.pull_request.state == 'open' && github.event.after == github.sha && github.event.pull_request.head.sha == github.sha"),
            job("owner", "github.repository_owner == 'acme' && github.event.repository.name == 'app' && github.event.repository.owner.login == 'acme' && github.event.pull_request.base.repo.name == 'app' && github.event.pull_request.head.repo.owner.login == 'acme'"),
            job("number", "github.event.number == 1"),
        ]
        .concat();
        let got = |src: &str| plan_of(src).iter().map(|l| (l.job.clone(), l.at, l.reason.clone())).collect::<Vec<_>>();
        let row = |j: &str, at: Where, r: Option<&str>| (j.to_string(), at, r.map(str::to_string));
        assert_eq!(
            got(&format!("on: pull_request\njobs:\n{jobs}")),
            [
                row("not_closed", Where::Docker, None),
                row("opened", Where::NotRun, Some("if: unknown locally (true when github.event.action is opened, false when synchronize or reopened)")),
                row("fork_guard", Where::Docker, None),
                row("ready", Where::Docker, None),
                row("open", Where::Docker, None),
                row("owner", Where::Docker, None),
                row("number", Where::NotRun, Some("if: unknown locally (github.event.number is null here)")),
            ]
        );
        // `types: [opened]`: the run stands for `opened` alone
        let src = format!("on:\n  pull_request:\n    types: [opened]\njobs:\n{}{}", job("opened", "github.event.action == 'opened'"), job("sync", "github.event.action == 'synchronize'"));
        assert_eq!(got(&src), [row("opened", Where::Docker, None)]);
    }

    /// The base branch (`origin/HEAD` here), the head branch and the author (`gh`'s login) fill the event when lkc has
    /// them, and are unknown when it doesn't: never `main` or `''` by assumption.
    #[test]
    fn the_branches_and_the_author_are_filled_or_unknown() {
        let job = |name: &str, cond: &str| format!("  {name}:\n    if: {cond}\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ${{{{ github.event.pull_request.base.ref }}}}\n");
        let src = ["on: pull_request\njobs:\n".to_string(), job("base", "github.base_ref == 'develop' && github.event.pull_request.base.ref == 'develop' && github.event.repository.default_branch == 'develop'"), job("head", "github.head_ref == 'feature' && github.event.pull_request.head.ref == 'feature'"), job("dependabot", "github.event.pull_request.user.login == 'dependabot[bot]'"), job("me", "github.event.sender.login == 'octocat' && github.event.pull_request.user.login == 'octocat'")].concat();
        let got = |cx: &Ctx| legs(".github/workflows/ci.yml", &src, &[], cx).iter().map(|l| (l.job.clone(), l.at, l.reason.clone())).collect::<Vec<_>>();
        let row = |j: &str, at: Where, r: Option<&str>| (j.to_string(), at, r.map(str::to_string));
        let known = pr_ctx("abc123", "acme/app", "feature", "develop", "octocat", Map::new());
        assert_eq!(got(&known), [row("base", Where::Docker, None), row("head", Where::Docker, None), row("me", Where::Docker, None)]);
        let StepKind::Run { script, .. } = &legs(".github/workflows/ci.yml", &src, &[], &known)[0].steps[0].kind else { panic!() };
        assert_eq!(script, "echo develop");
        let unknown = |what: &[&str]| format!("if: unknown locally ({} is null here)", what.join(" is null here; "));
        assert_eq!(
            got(&pr_ctx("abc123", "acme/app", "", "", "", Map::new())),
            [
                row("base", Where::NotRun, Some(&unknown(&["github.base_ref", "github.event.pull_request.base.ref", "github.event.repository.default_branch"]))),
                row("head", Where::NotRun, Some(&unknown(&["github.head_ref", "github.event.pull_request.head.ref"]))),
                row("dependabot", Where::NotRun, Some(&unknown(&["github.event.pull_request.user.login"]))),
                row("me", Where::NotRun, Some(&unknown(&["github.event.sender.login", "github.event.pull_request.user.login"]))),
            ]
        );
    }

    /// `github.actor` is who pushes, gh's login as for `sender.login`; unknown without one, never a guess.
    #[test]
    fn the_actor_is_the_gh_login() {
        let src = "on: pull_request\njobs:\n  t:\n    if: github.actor != 'dependabot[bot]'\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ${{ github.actor }}\n";
        let plan = |login: &str| legs(".github/workflows/ci.yml", src, &[], &pr_ctx("abc123", "acme/app", "feature", "main", login, Map::new()));
        let l = plan("octocat");
        let StepKind::Run { script, .. } = &l[0].steps[0].kind else { panic!("{:?}", l[0]) };
        assert_eq!((l[0].at, script.as_str()), (Where::Docker, "echo octocat"));
        let l = plan("");
        assert_eq!((l[0].at, l[0].reason.as_deref()), (Where::NotRun, Some("if: unknown locally (github.actor is null here)")));
    }

    /// `user:` of gh's `hosts.yml` for github.com: the login only.
    #[test]
    fn the_gh_login_is_its_hosts_user() {
        assert_eq!(gh_user("github.com:\n    users:\n        octocat:\n            git_protocol: ssh\n    git_protocol: ssh\n    user: octocat\n"), "octocat");
        assert_eq!(gh_user("ghe.example.com:\n    user: someone\n"), "");
        assert_eq!(gh_user(""), "");
    }

    /// A false `if:` that rests on what this host lacks (here the PR's title) is unknown here, not false: the job is not
    /// run, keeping its steps and their warnings, and the jobs that need it stay planned (and not run). A job's `if:`
    /// can't read secrets or env on GitHub. `github.event.label` is not in a pull_request payload for a push: null on
    /// GitHub too, so `label` is skipped for sure.
    #[test]
    fn a_job_if_false_only_here_is_not_run() {
        let job = |name: &str, extra: &str| format!("  {name}:\n{extra}    runs-on: ubuntu-latest\n    steps:\n      - run: echo {name}\n");
        let src = ["on: pull_request\njobs:\n".to_string(), job("preview", "    if: vars.PREVIEW == 'on' || contains(github.event.pull_request.title, '[preview]')\n"), job("e2e", "    needs: preview\n"), job("label", "    if: github.event.label.name == 'deploy'\n"), job("unit", "")].concat();
        let l = plan_of(&src);
        let got: Vec<_> = l.iter().map(|l| (l.job.as_str(), l.at, l.reason.as_deref())).collect();
        assert_eq!(got, [("preview", Where::NotRun, Some("if: unknown locally (github.event.pull_request.title is null here)")), ("e2e", Where::Docker, None), ("unit", Where::Docker, None)]);
        assert_eq!(l[0].steps[0].warnings, ["var PREVIEW was empty"], "the job's warnings are kept");
        // `PREVIEW=on` in the vars file: true whatever the title
        let mut cx = pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new());
        cx.vars.insert("PREVIEW".into(), json!("on"));
        let l = legs(".github/workflows/ci.yml", &src, &[], &cx);
        assert_eq!(l.iter().map(|l| (l.job.as_str(), l.at)).collect::<Vec<_>>(), [("preview", Where::Docker), ("e2e", Where::Docker), ("unit", Where::Docker)]);
    }

    /// The same at step level, through GitHub's env pattern (a step's `if:` can't read secrets): skipped with the reason,
    /// not a silent no-op. A missing var stays `''`, as on GitHub, and a secret set empty in the secrets file is
    /// known-empty, with no warning.
    #[test]
    fn a_step_if_false_only_here_is_skipped() {
        let src = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      HAS_KEY: ${{ secrets.DEPLOY_KEY != '' }}\n      HAS_EMPTY: ${{ secrets.EMPTY != '' }}\n    steps:\n      - name: deploy\n        if: env.HAS_KEY == 'true'\n        run: ./deploy\n      - if: vars.LH_GATE\n        run: lhci\n      - if: env.HAS_EMPTY == 'true'\n        run: never\n      - if: github.event_name == 'push' && env.HAS_KEY == 'true'\n        run: never\n";
        let mut cx = pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new());
        cx.secrets.insert("EMPTY".into(), json!(""));
        let s = legs(".github/workflows/ci.yml", src, &[], &cx).remove(0).steps;
        assert_eq!(s[0].kind, StepKind::Skip("if: unknown locally (secret DEPLOY_KEY missing)".into()));
        assert_eq!((&s[1].kind, &s[1].warnings), (&StepKind::Off, &vec!["var LH_GATE was empty".to_string()]));
        let s2 = plan_late(&s[2], &SoFar::default());
        assert_eq!((s2.kind, s2.warnings.len()), (StepKind::Off, 0));
        assert_eq!(reached(&s[3]), StepKind::Off, "false before it reads the env value: false for sure");
    }

    /// GitHub merges a step's own `env:` into the `env` context before it evaluates the step's `if:`, so the env pattern
    /// works on the step itself, for a `run:` or a `uses:` step.
    #[test]
    fn a_steps_own_env_is_seen_by_its_if() {
        let src = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - name: deploy\n        env:\n          HAS_TOKEN: ${{ secrets.TOKEN != '' }}\n        if: env.HAS_TOKEN == 'true'\n        run: exit 1\n      - uses: foo/bar@v1\n        env:\n          GO: 'no'\n        if: env.GO == 'no'\n";
        let kinds = |secrets: Value| {
            let mut cx = pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new());
            cx.secrets = secrets.as_object().unwrap().clone();
            legs(".github/workflows/ci.yml", src, &[], &cx).remove(0).steps.iter().map(reached).collect::<Vec<_>>()
        };
        let uses = StepKind::Skip("unsupported-uses: foo/bar@v1".into());
        assert!(matches!(&kinds(json!({"TOKEN": "t"}))[..], [StepKind::Run { .. }, u] if *u == uses), "{:?}", kinds(json!({"TOKEN": "t"})));
        assert_eq!(kinds(json!({"TOKEN": ""}))[0], StepKind::Off);
        assert_eq!(kinds(json!({}))[0], StepKind::Skip("if: unknown locally (secret TOKEN missing)".into()));
    }

    /// After a step that runs, `$GITHUB_ENV` and `$GITHUB_OUTPUT` may have set what a step reads from `env` or `steps`:
    /// such a step, `run:` or `uses:`, is planned when it is reached (`plan_late`), with the env it really gets (the
    /// job's, then what `$GITHUB_ENV` carried, then its own) and the `steps` context so far.
    #[test]
    fn what_github_env_and_outputs_decide_is_planned_when_reached() {
        let src = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      JOB: j\n    steps:\n      - if: env.FLAG == 'true'\n        run: echo first\n      - id: changes\n        run: echo FLAG=true >> \"$GITHUB_ENV\"\n      - name: gate\n        if: env.FLAG == 'true' && steps.changes.outputs.web == 'true'\n        run: echo ${{ env.FLAG }} ${{ env.JOB }}\n      - name: plain\n        run: echo no expression\n      - uses: foo/bar@v1\n        if: env.FLAG == 'true'\n      - uses: actions/checkout@v4\n        if: env.JOB == 'j'\n";
        let l = legs(".github/workflows/ci.yml", src, &[], &pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new())).remove(0);
        let s = &l.steps;
        assert_eq!(s[0].kind, StepKind::Off, "nothing ran before it: FLAG is null for sure");
        assert!(matches!(s[1].kind, StepKind::Run { .. }) && matches!(s[3].kind, StepKind::Run { .. }), "{:?}", s[3].kind);
        assert_eq!(s[1].id.as_deref(), Some("changes"));
        assert!(matches!(s[2].kind, StepKind::Late(_)), "{:?}", s[2].kind);
        let late = |carried: std::collections::BTreeMap<String, String>, steps: Map<String, Value>| plan_late(&s[2], &SoFar { env: carried, steps, ..SoFar::default() }).kind;
        let uses = |carried: std::collections::BTreeMap<String, String>| plan_late(&s[4], &SoFar { env: carried, ..SoFar::default() }).kind;
        assert!(matches!((&s[4].kind, &s[5].kind), (StepKind::Late(_), StepKind::Late(_))), "{:?}", s[4].kind);
        assert_eq!(reached(&s[5]), StepKind::Noop, "JOB is planned: known");
        let carried = |kv: &[(&str, &str)]| kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>();
        let changes = |web: &str| json!({"changes": {"outputs": {"web": web}, "outcome": "success", "conclusion": "success"}}).as_object().unwrap().clone();
        let k = late(carried(&[("FLAG", "true")]), changes("true"));
        let StepKind::Run { script, env, .. } = &k else { panic!("{k:?}") };
        assert_eq!((script.as_str(), &env["FLAG"]), ("echo true j", &json!("true")));
        assert_eq!(late(carried(&[]), changes("true")), StepKind::Off, "no FLAG in $GITHUB_ENV: null for sure");
        assert_eq!(late(carried(&[("FLAG", "true")]), changes("false")), StepKind::Off);
        let stood_in = json!({"changes": null}).as_object().unwrap().clone(); // an action lkc stood in for
        assert_eq!(late(carried(&[("FLAG", "true")]), stood_in), StepKind::Skip("unsupported-if: steps.changes.outputs.web".into()));
        assert_eq!((uses(carried(&[])), uses(carried(&[("FLAG", "true")]))), (StepKind::Off, StepKind::Skip("unsupported-uses: foo/bar@v1".into())), "a uses: step's if: too");
    }

    /// The image is chosen before the leg starts, so a setup action's version is read then, as the steps before it may
    /// leave the env: a key the workflow sets stays known after an action lkc stands in for (which may only add keys),
    /// but after a step that runs, `$GITHUB_ENV` may have changed it, so the version is unknown: no image.
    #[test]
    fn a_setup_version_a_step_before_may_change_is_unknown() {
        let wf = |first: &str| plan_of(&format!("on: pull_request\nenv:\n  NODE: '22'\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - {first}\n      - uses: actions/setup-node@v4\n        with:\n          node-version: ${{{{ env.NODE }}}}\n      - run: node -v\n")).remove(0);
        let node = |v: Option<&str>| Some(("node".to_string(), v.map(str::to_string)));
        let l = wf("uses: actions/checkout@v4");
        assert_eq!((l.image.as_deref(), &l.steps[1].setup), (Some("node:22-bookworm"), &node(Some("22"))));
        let l = wf("run: echo NODE=20 >> \"$GITHUB_ENV\"");
        assert_eq!((l.at, l.reason.as_deref(), &l.steps[1].setup), (Where::NotRun, Some("needs-image"), &node(None)));
    }

    /// A step's `timeout-minutes` is whole minutes, as GitHub's runner truncates it; 0 is none. One that reads what lkc
    /// doesn't know leaves the step out, and one `$GITHUB_ENV` decides is read when the step is reached.
    #[test]
    fn a_steps_timeout_is_whole_minutes() {
        let src = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    strategy:\n      matrix:\n        t: [3]\n    steps:\n      - run: a\n        timeout-minutes: 1.9\n      - run: b\n        timeout-minutes: 0\n      - run: c\n        timeout-minutes: ${{ matrix.t }}\n      - run: d\n        timeout-minutes: ${{ github.event.number }}\n      - run: e\n        timeout-minutes: ${{ env.T }}\n";
        let s = plan_of(src).remove(0).steps;
        let min = |m: u64| Some(std::time::Duration::from_secs(m * 60));
        assert_eq!((s[0].timeout, s[1].timeout, s[2].timeout), (min(1), None, min(3)));
        assert_eq!(s[3].kind, StepKind::Skip("timeout-minutes unknown locally (github.event.number is null here)".into()));
        let e = plan_late(&s[4], &SoFar { env: [("T".to_string(), "4".to_string())].into(), ..SoFar::default() });
        assert!(matches!((&s[4].kind, &e.kind), (StepKind::Late(_), StepKind::Run { .. })), "{:?}", e.kind);
        assert_eq!(e.timeout, min(4));
    }

    /// A step whose `if:` is false here is false on GitHub too (`Off`): GitHub skips it, so `steps.<id>` reads `skipped`,
    /// its outputs empty, at plan time when nothing ran before, as when it is reached. An id nothing has is null.
    #[test]
    fn a_step_whose_if_is_false_reads_as_skipped() {
        let src = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - id: y\n        if: github.event_name == 'push'\n        run: echo never\n      - if: steps.y.outcome == 'skipped' && steps.y.conclusion == 'skipped' && steps.y.outputs.z == ''\n        run: exit 1\n      - if: steps.nope.outcome == ''\n        run: echo absent\n";
        let s = plan_of(src).remove(0).steps;
        assert_eq!(s[0].kind, StepKind::Off);
        assert!(matches!(s[1].kind, StepKind::Run { .. }), "{:?}", s[1].kind);
        assert!(matches!(reached(&s[2]), StepKind::Run { .. }), "{:?}", s[2].kind);
    }

    /// GitHub rejects an `if:` that reads a context its place doesn't allow: `secrets` in any `if:`, and anything but
    /// `github`, `needs`, `vars` and `inputs` in a job's. It checks every read, reached or not, and rejects the whole
    /// file, so the job is planned not run with that reason whatever else holds: a declared secret, a skipped job it
    /// needs, a runner lkc leaves to GitHub.
    #[test]
    fn an_if_reading_a_context_github_rejects_there_is_not_run() {
        let job = |name: &str, extra: &str, os: &str, step: &str| format!("  {name}:\n{extra}    runs-on: {os}\n    steps:\n      - {step}run: echo {name}\n");
        let src = [
            "on: pull_request\njobs:\n".to_string(),
            job("secret", "    if: secrets.DEPLOY_TOKEN != ''\n", "ubuntu-latest", ""),
            job("unreached", "    if: github.event_name == 'push' && secrets.X != ''\n", "ubuntu-latest", ""),
            job("env", "    if: env.X == 'y'\n", "ubuntu-latest", ""),
            job("matrix", "    if: ${{ matrix.os == 'x' }}\n", "ubuntu-latest", ""),
            job("step", "", "windows-latest", "if: secrets.X != ''\n        "),
            job("off", "    if: github.event_name == 'push'\n", "ubuntu-latest", ""),
            job("after_off", "    needs: off\n", "ubuntu-latest", "if: ${{ SECRETS.X }}\n        "),
            job("ok", "    if: vars.X == '' && github.event_name == 'pull_request'\n", "ubuntu-latest", "if: env.A == matrix.b && runner.os == 'Linux'\n        "),
        ]
        .concat();
        let mut cx = pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new());
        cx.secrets = json!({"DEPLOY_TOKEN": "t", "X": "x"}).as_object().unwrap().clone();
        let got: Vec<_> = legs(".github/workflows/ci.yml", &src, &[], &cx).iter().map(|l| (l.job.clone(), l.at, l.reason.clone())).collect();
        let bad = |j: &str, c: &str, at: &str| (j.to_string(), Where::NotRun, Some(format!("invalid on GitHub: {c} is not allowed in jobs.<job_id>.{at}")));
        assert_eq!(got, [bad("secret", "secrets", "if"), bad("unreached", "secrets", "if"), bad("env", "env", "if"), bad("matrix", "matrix", "if"), bad("step", "secrets", "steps.if"), bad("after_off", "secrets", "steps.if"), ("ok".to_string(), Where::Docker, None)]);
    }

    /// GitHub checks every expression against the contexts its place allows (the docs' context-availability table, the
    /// workflow parser's schema where they differ), reached or not, and rejects the whole file otherwise; and a step id
    /// used twice in a job, in any case. Each such job is not run, naming the place; a valid one in each place runs.
    #[test]
    fn a_context_its_place_does_not_allow_is_invalid_on_github() {
        let job = |name: &str, body: &str| format!("  {name}:\n    runs-on: ubuntu-latest\n{body}");
        let step = |name: &str, fields: &str| job(name, &format!("    steps:\n      - {fields}\n"));
        let jobs = [
            job("jobenv", "    env:\n      A: ${{ env.X }}\n    steps:\n      - run: a\n"),
            "  runson:\n    runs-on: ${{ secrets.R }}\n    steps:\n      - run: a\n".to_string(),
            job("strategy", "    strategy:\n      matrix:\n        os: ${{ fromJSON(matrix.x) }}\n    steps:\n      - run: a\n"),
            job("container", "    container: ${{ env.IMG }}\n    steps:\n      - run: a\n"),
            job("services", "    services:\n      db:\n        image: ${{ secrets.IMG }}\n    steps:\n      - run: a\n"),
            job("jobtimeout", "    timeout-minutes: ${{ env.T }}\n    steps:\n      - run: a\n"),
            job("jobcoe", "    continue-on-error: ${{ secrets.C }}\n    steps:\n      - run: a\n"),
            step("with", "uses: actions/checkout@v4\n        with:\n          ref: ${{ foo.ref }}"),
            step("name", "name: ${{ bar.x }}\n        run: a"),
            step("steptimeout", "timeout-minutes: ${{ baz.t }}\n        run: a"),
            step("stepenv", "env:\n          A: ${{ jobs.x }}\n        run: a"),
            step("wd", "working-directory: ${{ qux }}\n        run: a"),
            step("run", "run: echo ${{ nope.x }}"),
            step("shell", "shell: ${{ matrix.sh }}\n        run: a"),
            job("dupid", "    steps:\n      - id: build\n        run: a\n      - id: Build\n        run: b\n"),
            job("ok", "    env:\n      S: ${{ secrets.S }}\n    container:\n      image: node:22\n      env:\n        E: ${{ env.X }} ${{ secrets.Y }}\n      credentials:\n        password: ${{ secrets.P }}\n    steps:\n      - id: a\n        name: ${{ env.N }}\n        timeout-minutes: ${{ matrix.t || 5 }}\n        continue-on-error: ${{ secrets.C == '' }}\n        working-directory: ${{ runner.temp }}\n        env:\n          X: ${{ steps.b.outputs.x }} ${{ job.status }}\n        run: echo ${{ secrets.S }}\n      - id: b\n        uses: actions/setup-node@v4\n        with:\n          node-version: ${{ needs.x.outputs.v }}\n"),
        ]
        .concat();
        let got: Vec<_> = plan_of(&format!("on: pull_request\njobs:\n{jobs}")).iter().map(|l| (l.job.clone(), l.reason.clone().unwrap_or_default())).collect();
        let bad = |j: &str, c: &str, at: &str| (j.to_string(), format!("invalid on GitHub: {c} is not allowed in jobs.<job_id>.{at}"));
        let want = [
            bad("jobenv", "env", "env"),
            bad("runson", "secrets", "runs-on"),
            bad("strategy", "matrix", "strategy"),
            bad("container", "env", "container"),
            bad("services", "secrets", "services"),
            bad("jobtimeout", "env", "timeout-minutes"),
            bad("jobcoe", "secrets", "continue-on-error"),
            bad("with", "foo", "steps.with"),
            bad("name", "bar", "steps.name"),
            bad("steptimeout", "baz", "steps.timeout-minutes"),
            bad("stepenv", "jobs", "steps.env"),
            bad("wd", "qux", "steps.working-directory"),
            bad("run", "nope", "steps.run"),
            ("shell".to_string(), "invalid on GitHub: an expression is not allowed in jobs.<job_id>.steps.shell".to_string()),
            ("dupid".to_string(), "invalid on GitHub: the step id Build is used twice".to_string()),
        ];
        assert_eq!(got[..want.len()], want);
        assert!(!got[want.len()].1.starts_with("invalid"), "{:?}", got[want.len()]);
        let l = plan_of("on: pull_request\nenv:\n  A: ${{ matrix.x }}\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: a\n");
        assert_eq!(l[0].reason.as_deref(), Some("invalid on GitHub: matrix is not allowed in env"), "the workflow's env");
    }

    /// GitHub's pattern for a secret in an `if:`: `env: HAS_TOKEN: ${{ secrets.TOKEN != '' }}`, then `if: env.HAS_TOKEN
    /// == 'true'`. A value that read a missing secret (at workflow, job or step level) carries that into any `if:` that
    /// reads it, which is unknown whether it comes out true or false; one set over it without a secret is known again.
    #[test]
    fn a_missing_secret_routed_through_env_leaves_an_if_unknown() {
        let src = "on: pull_request\nenv:\n  WF_TOKEN: ${{ secrets.WF }}\n  OVER: ${{ secrets.WF }}\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      HAS_TOKEN: ${{ secrets.DEPLOY_TOKEN != '' }}\n      OVER: plain\n    steps:\n      - name: deploy\n        if: env.HAS_TOKEN == 'true'\n        run: exit 1\n      - name: no deploy\n        if: env.HAS_TOKEN != 'true'\n        run: echo none\n      - env:\n          COPY: x${{ env.WF_TOKEN }}\n        if: env.WF_TOKEN != '' || env.COPY == 'x'\n        run: echo wf\n      - if: env.OVER == 'plain'\n        run: echo over\n";
        let kinds = |secrets: &[(&str, &str)]| {
            let mut cx = pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new());
            cx.secrets = secrets.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
            legs(".github/workflows/ci.yml", src, &[], &cx).remove(0).steps.iter().map(|s| match reached(s) {
                StepKind::Run { .. } => "run".to_string(),
                StepKind::Noop => "noop".to_string(),
                StepKind::Off => "off".to_string(),
                StepKind::Skip(r) => r,
                StepKind::Late(_) => unreachable!(),
            }).collect::<Vec<_>>()
        };
        let unknown = |s: &str| format!("if: unknown locally (secret {s} missing)");
        assert_eq!(kinds(&[]), [unknown("DEPLOY_TOKEN"), unknown("DEPLOY_TOKEN"), unknown("WF"), "run".into()]);
        assert_eq!(kinds(&[("DEPLOY_TOKEN", ""), ("WF", "")]), ["off", "run", "run", "run"], "empty on GitHub too");
        assert_eq!(kinds(&[("DEPLOY_TOKEN", "t"), ("WF", "w")]), ["run", "off", "run", "run"]);
    }

    #[test]
    fn missing_secrets_in_a_service_env_warn_on_run_steps() {
        let l = plan_of("on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    services:\n      db:\n        image: postgres:16\n        env:\n          POSTGRES_PASSWORD: ${{ secrets.DBPW }}\n    steps:\n      - run: a\n      - uses: foo/bar@v1\n");
        assert_eq!(l[0].services[0].env["POSTGRES_PASSWORD"], "");
        let w: Vec<_> = l[0].steps.iter().map(|s| s.warnings.clone()).collect();
        assert_eq!(w, [vec!["secret DBPW was empty"], vec![]]);
    }

    /// `vars.*` in a step's `if:`, `env:`, `run:` and `with:`, and in a job's `if:` and `env:`: the repo's value, else
    /// empty with a warning on the step. A step an empty var turns off is the usual false-`if` no-op, not skipped.
    #[test]
    fn vars_resolve_everywhere_and_missing_ones_warn() {
        let src = "on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    if: vars.SKIP != 'true'\n    env:\n      JOBV: ${{ vars.JOBV }}\n    steps:\n      - uses: actions/setup-node@v4\n        with:\n          node-version: ${{ vars.NODE }}\n      - name: lighthouse\n        if: vars.LH_GATE\n        run: npx lhci autorun\n      - if: vars.ON\n        env:\n          V: ${{ vars.ON }}\n        run: echo ${{ vars.ON }} ${{ vars.NOPE }}\n  off:\n    runs-on: ubuntu-latest\n    if: vars.OFF_JOB\n    steps:\n      - run: never\n";
        let mut cx = pr_ctx("abc123", "acme/app", "feature", "main", "", Map::new());
        cx.vars = json!({"NODE": "22", "ON": "yes"}).as_object().unwrap().clone();
        let l = legs(".github/workflows/ci.yml", src, &[], &cx);
        assert_eq!(l.len(), 1, "a job whose if: reads an empty var is off, as on GitHub");
        assert_eq!((l[0].at, l[0].image.as_deref()), (Where::Docker, Some("node:22-bookworm")), "with: reads vars");
        let s = &l[0].steps;
        assert_eq!((&s[0].kind, s[0].warnings.len()), (&StepKind::Noop, 0));
        assert_eq!((&s[1].kind, &s[1].warnings), (&StepKind::Off, &vec!["var LH_GATE was empty".to_string()]), "a no-op, not skipped");
        let StepKind::Run { script, env, .. } = &s[2].kind else { panic!("{:?}", s[2]) };
        assert_eq!((script.as_str(), &env["V"], &env["JOBV"]), ("echo yes ", &json!("yes"), &json!("")));
        assert_eq!(s[2].warnings, ["var SKIP was empty", "var JOBV was empty", "var NOPE was empty"]);
        cx.vars.remove("NODE");
        let l = legs(".github/workflows/ci.yml", src, &[], &cx);
        assert_eq!((l[0].at, l[0].reason.as_deref()), (Where::NotRun, Some("needs-image")));
        assert_eq!(l[0].steps[0].warnings, ["var NODE was empty"], "why there is no image");
    }

    /// The final review's repros (each passes actionlint and GitHub reads it): a wrapped step `name:`, a plain `run:`
    /// continued on the next line, a wrapped job `env:` value. Every step and job after the wrap is planned.
    #[test]
    fn wrapped_plain_scalars_lose_no_step_or_job() {
        let l = plan_of("on: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - name: Build the app with a name long enough\n          to wrap\n        run: echo build\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 7\n");
        assert_eq!(l.iter().map(|l| (l.job.as_str(), l.at)).collect::<Vec<_>>(), [("build", Where::Docker), ("test", Where::Docker)]);
        assert_eq!(l[0].steps[0].name, "Build the app with a name long enough to wrap");
        let script = |s: &Step| match &s.kind {
            StepKind::Run { script, .. } => script.clone(),
            k => panic!("{k:?}"),
        };
        assert_eq!(script(&l[1].steps[0]), "exit 7");
        let l = plan_of("on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo first\n          second\n      - run: exit 7\n");
        assert_eq!(l[0].steps.iter().map(script).collect::<Vec<_>>(), ["echo first second", "exit 7"]);
        let l = plan_of("on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      LONG: a value that\n        wraps\n    steps:\n      - run: exit 7\n");
        let StepKind::Run { script, env, .. } = &l[0].steps[0].kind else { panic!("{:?}", l[0]) };
        assert_eq!((script.as_str(), &env["LONG"]), ("exit 7", &json!("a value that wraps")));
    }

    /// YAML the parser can't read (here a multi-line quoted scalar) is reported, not planned short.
    #[test]
    fn a_multi_line_quoted_scalar_is_unsupported_yaml() {
        let l = plan_of("on: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - name: \"Build the\n          app\"\n        run: echo build\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 7\n");
        assert_eq!(l.len(), 1, "{l:?}");
        assert_eq!((l[0].at, l[0].reason.as_deref()), (Where::NotRun, Some("unsupported-yaml")));
    }

    /// Where the line scan and the parse disagree on a job's steps (flow-style steps here), the job is not planned.
    #[test]
    fn a_job_whose_steps_the_scan_does_not_see_is_unsupported_yaml() {
        let l = plan_of("on: pull_request\njobs:\n  flow:\n    runs-on: ubuntu-latest\n    steps: [{run: a}, {run: exit 7}]\n  ok:\n    runs-on: ubuntu-latest\n    steps:\n      - run: b\n");
        assert_eq!(l.iter().map(|l| (l.job.as_str(), l.at, l.reason.as_deref())).collect::<Vec<_>>(), [("flow", Where::NotRun, Some("unsupported-yaml")), ("ok", Where::Docker, None)]);
    }

    /// A job's `continue-on-error` is read per leg, matrix included, and is the leg's: its steps keep their own, so a
    /// failure still ends the leg.
    #[test]
    fn job_continue_on_error_is_read_per_leg() {
        let l = plan_of("on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    continue-on-error: ${{ matrix.experimental }}\n    strategy:\n      matrix:\n        node: [20]\n        experimental: [false]\n        include:\n          - node: 22\n            experimental: true\n    steps:\n      - run: a\n      - run: b\n  plain:\n    runs-on: ubuntu-latest\n    continue-on-error: true\n    steps:\n      - run: c\n");
        let coe = |job: &str, node: Option<&str>| {
            let leg = l.iter().find(|l| l.job == job && l.matrix.get("node").and_then(Value::as_str) == node).unwrap_or_else(|| panic!("{job} {node:?}: {l:?}"));
            (leg.continue_on_error, leg.steps.iter().map(|s| s.continue_on_error).collect::<Vec<_>>())
        };
        assert_eq!(coe("t", Some("20")), (false, vec![false, false]));
        assert_eq!(coe("t", Some("22")), (true, vec![false, false]));
        assert_eq!(coe("plain", None), (true, vec![false]));
    }

    fn with_matrix(extra: &str) -> String {
        format!("name: CI\non: pull_request\njobs:\n  test:\n    runs-on: ${{{{ matrix.os }}}}\n    strategy:\n      matrix:\n        os: [ubuntu-latest, macos-latest]\n        {extra}\n    steps:\n      - run: hi\n")
    }

    #[test]
    fn multi_key_flow_maps_in_a_matrix_are_reported_not_dropped() {
        let mut cases = vec![plan_of(FLOWMAP)];
        for extra in ["exclude: [{os: macos-latest, node: 20}]", "config: [{a: 1, b: 2}]"] {
            cases.push(plan_of(&with_matrix(extra)));
        }
        for l in cases {
            assert_eq!(l.len(), 1);
            assert_eq!((l[0].job.as_str(), l[0].at, l[0].reason.as_deref()), ("test", Where::NotRun, Some("unsupported-yaml")));
        }
        // a one-key flow map is read correctly
        let l = plan_of(&with_matrix("include: [{os: windows-latest}]"));
        assert_eq!(l.len(), 3);
        assert_eq!(l.iter().filter(|l| l.at == Where::GithubOnly).count(), 1);
    }

    #[test]
    fn step_lines_point_at_each_item() {
        assert_eq!(step_lines(PR, "test"), [10, 11, 13]);
        assert_eq!(step_lines(PR, "nope"), Vec::<usize>::new());
        // GitHub-style list at the key's own indentation
        assert_eq!(step_lines("jobs:\n  a:\n    steps:\n    - run: x\n    - run: y\n  b:\n    steps:\n      - run: z\n", "a"), [4, 5]);
        assert_eq!(step_lines("jobs:\n  a:\n    steps:\n    - run: x\n    - run: y\n  b:\n    steps:\n      - run: z\n", "b"), [8]);
    }

    fn sh(dir: &std::path::Path, args: &[&str]) {
        let o = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// A repo whose HEAD has `pr.yml` (echo old) and a Dockerfile for job `test`; the working tree then drifts from HEAD.
    fn temp_repo(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lkc-workflow-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".github/workflows")).unwrap();
        std::fs::create_dir_all(dir.join(".looka/ci")).unwrap();
        std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
        let wf = dir.join(".github/workflows/pr.yml");
        std::fs::write(&wf, "name: CI\non: pull_request\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo old\n").unwrap();
        std::fs::write(dir.join(".looka/ci/test.Dockerfile"), "FROM scratch\n").unwrap();
        sh(&dir, &["init", "-q"]);
        sh(&dir, &["remote", "add", "origin", "git@github.com:acme/app.git"]);
        sh(&dir, &["add", "."]);
        sh(&dir, &["commit", "-q", "-m", "init"]);
        std::fs::write(&wf, std::fs::read_to_string(&wf).unwrap().replace("echo old", "echo new")).unwrap();
        std::fs::write(dir.join(".github/workflows/untracked.yml"), "on: pull_request\njobs:\n  x:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo x\n").unwrap();
        dir
    }

    #[test]
    fn plan_reads_workflows_at_rev() {
        let dir = temp_repo("rev");
        let l = plan(&dir, "HEAD", &Map::new(), &Map::new(), Map::new, &mut vec![]).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(l.len(), 1, "the untracked workflow is not at HEAD");
        assert_eq!(l[0].workflow, ".github/workflows/pr.yml");
        let StepKind::Run { script, .. } = &l[0].steps[0].kind else { panic!() };
        assert_eq!(script, "echo old");
        assert_eq!(l[0].dockerfile.as_deref(), Some(".looka/ci/test.Dockerfile"));
        assert!(plan(&dir, "HEAD", &Map::new(), &Map::new(), Map::new, &mut vec![]).is_err(), "not a repository any more");
    }

    /// The base is `origin/HEAD`'s branch, unknown without it. The head is the checked-out branch when `rev` is HEAD,
    /// else the one branch whose tip `rev` is; unknown when two branches are there, never `''`.
    #[test]
    fn plan_reads_the_branches_from_local_refs() {
        let dir = temp_repo("refs");
        let refs = |rev: &str| {
            let l = plan(&dir, rev, &Map::new(), &Map::new(), Map::new, &mut vec![]).unwrap();
            (l[0].github.get("head_ref").cloned(), l[0].github.get("base_ref").cloned())
        };
        sh(&dir, &["checkout", "-q", "-b", "feat"]);
        sh(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop"]);
        assert_eq!(refs("HEAD"), (Some(json!("feat")), Some(json!("develop"))));
        sh(&dir, &["commit", "-q", "--allow-empty", "-m", "two"]);
        sh(&dir, &["checkout", "-q", "--detach"]);
        assert_eq!(refs("HEAD").0, Some(json!("feat")), "the one branch at that commit");
        sh(&dir, &["branch", "other"]);
        sh(&dir, &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"]);
        assert_eq!(refs("HEAD"), (None, None), "two branches there; no origin/HEAD");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_finds_the_repo_from_a_subdirectory_root() {
        let dir = temp_repo("subdir");
        let l = plan(&dir.join("sub/deep"), "HEAD", &Map::new(), &Map::new(), Map::new, &mut vec![]).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].workflow, ".github/workflows/pr.yml");
        assert_eq!(l[0].dockerfile.as_deref(), Some(".looka/ci/test.Dockerfile"));
    }

    #[test]
    fn plan_refuses_an_option_as_rev() {
        let e = plan(std::path::Path::new("."), "--output=/tmp/x", &Map::new(), &Map::new(), Map::new, &mut vec![]).unwrap_err();
        assert!(e.contains("--output"), "{e}");
    }

    #[test]
    fn repository_comes_from_an_origin_url() {
        for (u, want) in [("git@github.com:acme/app.git", "acme/app"), ("https://github.com/acme/app", "acme/app"), ("https://github.com/acme/app.git/", "acme/app"), ("app", "")] {
            assert_eq!(repo_slug(u), want, "{u}");
        }
    }
}
