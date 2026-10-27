//! The `${{ }}` subset `lkc ci` can evaluate locally: literals, `github`/`env`/`matrix`/`runner`/`secrets`/`vars`
//! paths, `== != && || !`, parentheses and `startsWith`/`contains`/`fromJSON`. Everything else is an `Err` that
//! names the unsupported part, so the caller can leave that job or step out and say why.

use serde_json::{Map, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ctx {
    pub github: Map<String, Value>,
    pub env: Map<String, Value>,
    pub matrix: Map<String, Value>,
    pub runner: Map<String, Value>,
    pub secrets: Map<String, Value>,
    pub vars: Map<String, Value>,
    /// why an `env` value rests on what lkc doesn't know (`secret X missing`, ...): an `if:` that reads it is unknown too
    pub unknown_env: BTreeMap<String, Vec<String>>,
    /// why an `env` key this ctx lacks may still be set on GitHub (a step before it may have set it through
    /// `$GITHUB_ENV`), each a note where `{key}` stands for the path read: reading one is unknown. None: it is null.
    pub env_open: Vec<String>,
    /// the `steps` context: `None` when it isn't known yet (planning), else each step so far by id; a null one is a step
    /// lkc stood in for or couldn't run, whose outputs and outcome it doesn't know (reading them is unsupported)
    pub steps: Option<Map<String, Value>>,
    /// why a step's outputs, outcome and conclusion rest on what lkc doesn't know: it ran on such a value
    pub unknown_steps: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Lit(Value),
    Path(String),
    Not,
    Op(Op),
    Open,
    Close,
    Comma,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Or,
    And,
    Eq,
    Ne,
}

enum Node {
    Lit(Value),
    Path(String),
    Not(Box<Node>),
    Bin(Op, Box<Node>, Box<Node>),
    Call(String, Vec<Node>),
}

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let mut out = vec![];
    let mut it = src.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let two = |a: char, b: char| c == a && src[i + 1..].starts_with(b);
        match c {
            _ if c.is_whitespace() => {}
            '(' => out.push(Tok::Open),
            ')' => out.push(Tok::Close),
            ',' => out.push(Tok::Comma),
            _ if two('&', '&') || two('|', '|') || two('=', '=') || two('!', '=') => {
                it.next();
                out.push(Tok::Op(match c {
                    '&' => Op::And,
                    '|' => Op::Or,
                    '=' => Op::Eq,
                    _ => Op::Ne,
                }));
            }
            '!' => out.push(Tok::Not),
            '\'' => {
                let mut s = String::new();
                loop {
                    match it.next() {
                        Some((_, '\'')) if it.peek().is_some_and(|p| p.1 == '\'') => {
                            it.next();
                            s.push('\'');
                        }
                        Some((_, '\'')) => break,
                        Some((_, ch)) => s.push(ch),
                        None => return Err("unterminated string".into()),
                    }
                }
                out.push(Tok::Lit(Value::String(s)));
            }
            _ if c.is_ascii_digit() || (c == '-' && src[i + 1..].starts_with(|d: char| d.is_ascii_digit())) => {
                let mut end = i + 1;
                while let Some(&(j, d)) = it.peek() {
                    if !(d.is_ascii_digit() || d == '.') {
                        break;
                    }
                    end = j + 1;
                    it.next();
                }
                out.push(Tok::Lit(serde_json::from_str(&src[i..end]).map_err(|_| format!("number {}", &src[i..end]))?));
            }
            _ if c.is_ascii_alphabetic() || c == '_' => {
                let mut end = i + 1;
                while let Some(&(j, d)) = it.peek() {
                    if !(d.is_ascii_alphanumeric() || matches!(d, '_' | '-' | '.')) {
                        break;
                    }
                    end = j + 1;
                    it.next();
                }
                out.push(match &src[i..end] {
                    "true" => Tok::Lit(Value::Bool(true)),
                    "false" => Tok::Lit(Value::Bool(false)),
                    "null" => Tok::Lit(Value::Null),
                    w => Tok::Path(w.to_string()),
                });
            }
            '<' | '>' => return Err(format!("operator {c}")),
            _ => return Err(format!("unexpected `{c}`")),
        }
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Tok>,
    at: usize,
}

impl Parser {
    fn eat(&mut self, t: &Tok) -> bool {
        let hit = self.toks.get(self.at) == Some(t);
        self.at += hit as usize;
        hit
    }

    // precedence, loosest first: || && (== !=) ! primary
    fn or(&mut self) -> Result<Node, String> {
        let mut l = self.and()?;
        while self.eat(&Tok::Op(Op::Or)) {
            l = Node::Bin(Op::Or, Box::new(l), Box::new(self.and()?));
        }
        Ok(l)
    }

    fn and(&mut self) -> Result<Node, String> {
        let mut l = self.eq()?;
        while self.eat(&Tok::Op(Op::And)) {
            l = Node::Bin(Op::And, Box::new(l), Box::new(self.eq()?));
        }
        Ok(l)
    }

    fn eq(&mut self) -> Result<Node, String> {
        let mut l = self.unary()?;
        loop {
            let op = if self.eat(&Tok::Op(Op::Eq)) {
                Op::Eq
            } else if self.eat(&Tok::Op(Op::Ne)) {
                Op::Ne
            } else {
                return Ok(l);
            };
            l = Node::Bin(op, Box::new(l), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Result<Node, String> {
        if self.eat(&Tok::Not) {
            return Ok(Node::Not(Box::new(self.unary()?)));
        }
        let t = self.toks.get(self.at).cloned().ok_or("unexpected end of expression")?;
        self.at += 1;
        match t {
            Tok::Lit(v) => Ok(Node::Lit(v)),
            Tok::Path(p) if self.eat(&Tok::Open) => {
                let mut args = vec![];
                if !self.eat(&Tok::Close) {
                    loop {
                        args.push(self.or()?);
                        if self.eat(&Tok::Close) {
                            break;
                        }
                        if !self.eat(&Tok::Comma) {
                            return Err(format!("{p}: expected `,` or `)`"));
                        }
                    }
                }
                Ok(Node::Call(p, args))
            }
            Tok::Path(p) => Ok(Node::Path(p)),
            Tok::Open => {
                let e = self.or()?;
                if self.eat(&Tok::Close) { Ok(e) } else { Err("expected `)`".into()) }
            }
            t => Err(format!("unexpected {t:?}")),
        }
    }
}

/// GitHub's truthiness: false, 0, "" and null are falsy; everything else (including `[]` and `"0"`) is truthy.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// How a value reads inside a string: null is empty, arrays and objects are JSON.
pub fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(*b as u8 as f64),
        Value::Number(n) => n.as_f64(),
        Value::String(s) if s.trim().is_empty() => Some(0.0),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `==` as GitHub does it: strings compare case-insensitively, other mismatched types compare as numbers
/// (null 0, true 1, "" 0, unparsable NaN), arrays and objects are never equal.
fn loose_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(x), Value::String(y)) => x.to_lowercase() == y.to_lowercase(),
        (Value::Array(_) | Value::Object(_), _) | (_, Value::Array(_) | Value::Object(_)) => false,
        _ => number(a).zip(number(b)).is_some_and(|(x, y)| x == y),
    }
}

fn get_ci<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    m.get(k).or_else(|| m.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v))
}

/// The top-level keys of a `pull_request` payload for `opened`, `synchronize` and `reopened`: any other `github.event`
/// key is null on GitHub too.
const EVENT_KEYS: [&str; 10] = ["action", "number", "pull_request", "repository", "sender", "before", "after", "organization", "enterprise", "installation"];

/// A context path, and whether its value rests on what lkc doesn't know (noted in `unknown`). An unknown property of
/// `env`, `matrix` or `github.event` is null, and a missing secret or var is `''`, as on GitHub (and noted in `warn`).
/// Unknown are: a missing secret, a `github` field lkc lacks, a null under a `github.event` key a pull_request payload
/// has (any other key is null on GitHub too), an `env` value that read one of these. `github` and `runner` have fields
/// with real values that lkc does not provide (`github.token`, `runner.temp`, ...), so only the ones it does are
/// allowed. Any other context (`steps`, `needs`, `inputs`, ...) is an error: all of these name the whole path.
fn path(p: &str, ctx: &Ctx, warn: &mut Vec<String>, unknown: &mut Vec<String>) -> Result<(Value, bool), String> {
    let mut segs = p.split('.');
    let head = segs.next().unwrap_or("").to_ascii_lowercase();
    let (map, known, missing): (&Map<String, Value>, Option<&[&str]>, Option<&str>) = match head.as_str() {
        "github" => (&ctx.github, Some(&["sha", "ref", "event_name", "workspace", "repository", "repository_owner", "repository_visibility", "head_ref", "base_ref", "actor", "event"]), None),
        "runner" => (&ctx.runner, Some(&["os", "arch"]), None),
        "env" => (&ctx.env, None, None),
        "matrix" => (&ctx.matrix, None, None),
        "steps" => (ctx.steps.as_ref().ok_or_else(|| p.to_string())?, None, None),
        "secrets" => (&ctx.secrets, None, Some("secret")),
        "vars" => (&ctx.vars, None, Some("var")),
        _ => return Err(p.to_string()),
    };
    let Some(first) = segs.next() else {
        // the whole of `secrets` would print every secret, and `github`/`runner` hold fields lkc doesn't provide;
        // `vars` goes with `secrets`, as the spec has it
        return if known.is_none() && missing.is_none() { Ok((Value::Object(map.clone()), false)) } else { Err(p.to_string()) };
    };
    let note = |to: &mut Vec<String>, w: String| {
        if !to.contains(&w) {
            to.push(w);
        }
    };
    if head == "steps" {
        if let Some((_, why)) = ctx.unknown_steps.iter().find(|(k, _)| k.eq_ignore_ascii_case(first)) {
            why.iter().for_each(|w| note(unknown, w.clone()));
            return Ok((Value::Null, true));
        }
    }
    if known.is_some_and(|k| !k.iter().any(|n| n.eq_ignore_ascii_case(first))) || (head == "steps" && get_ci(map, first).is_some_and(Value::is_null)) {
        return Err(p.to_string());
    }
    // `env` keys are case-sensitive, as on GitHub's Linux and macOS runners; every other property name is not
    let exact = head == "env";
    let mut cur = if exact { map.get(first) } else { get_ci(map, first) };
    if let (Some(what), None) = (missing, cur) {
        note(warn, format!("{what} {first} was empty"));
        if what == "secret" {
            note(unknown, format!("secret {first} missing")); // a var GitHub lacks is '' there too
        }
        return Ok((Value::String(String::new()), what == "secret")); // what GitHub gives for a missing secret or var
    }
    let key = segs.clone().next(); // of `github.event.<key>`
    for s in segs {
        cur = cur.and_then(Value::as_object).and_then(|m| get_ci(m, s));
    }
    let v = cur.cloned().unwrap_or(Value::Null);
    let lacks = match head.as_str() {
        "github" if first.eq_ignore_ascii_case("event") => v.is_null() && key.is_some_and(|k| EVENT_KEYS.iter().any(|e| e.eq_ignore_ascii_case(k))),
        "github" => v.is_null(),
        "env" if v.is_null() && !ctx.env_open.is_empty() && !map.contains_key(first) => {
            ctx.env_open.iter().for_each(|o| note(unknown, o.replace("{key}", p)));
            return Ok((v, true));
        }
        "env" => {
            let why = ctx.unknown_env.get(first);
            why.into_iter().flatten().for_each(|w| note(unknown, w.clone()));
            return Ok((v, why.is_some()));
        }
        _ => false,
    };
    if lacks {
        note(unknown, format!("{p} is null here"));
    }
    Ok((v, lacks))
}

fn call(name: &str, args: &[Node], ctx: &Ctx, warn: &mut Vec<String>, unknown: &mut Vec<String>, kleene: bool) -> Result<(Value, bool), String> {
    let f = name.to_ascii_lowercase();
    let want = match f.as_str() {
        "startswith" | "contains" => 2,
        "fromjson" => 1,
        _ => return Err(name.to_string()),
    };
    if args.len() != want {
        return Err(format!("{name}: takes {want} argument(s)"));
    }
    let a = args.iter().map(|n| ev(n, ctx, warn, unknown, kleene)).collect::<Result<Vec<_>, _>>()?;
    let u = a.iter().any(|(_, u)| *u);
    let a: Vec<Value> = a.into_iter().map(|(v, _)| v).collect();
    Ok((
        match f.as_str() {
            "startswith" => Value::Bool(text(&a[0]).to_lowercase().starts_with(&text(&a[1]).to_lowercase())),
            "contains" => Value::Bool(match &a[0] {
                Value::Array(xs) => xs.iter().any(|x| loose_eq(x, &a[1])),
                s => text(s).to_lowercase().contains(&text(&a[1]).to_lowercase()),
            }),
            _ => serde_json::from_str(&text(&a[0])).map_err(|e| format!("fromJSON: {e}"))?,
        },
        u,
    ))
}

/// A value, as GitHub computes it from lkc's values, and whether it rests on what lkc doesn't know (what, noted in
/// `unknown`): its truthiness when `kleene`, else the value itself, which an `&&` or `||` that decided its truthiness
/// without the unknown side has not decided.
fn ev(n: &Node, ctx: &Ctx, warn: &mut Vec<String>, unknown: &mut Vec<String>, kleene: bool) -> Result<(Value, bool), String> {
    Ok(match n {
        Node::Lit(v) => (v.clone(), false),
        Node::Path(p) => path(p, ctx, warn, unknown)?,
        Node::Not(x) => {
            let (v, u) = ev(x, ctx, warn, unknown, kleene)?;
            (Value::Bool(!truthy(&v)), u)
        }
        // like GitHub's, `&&` and `||` yield an operand, and the right side is not evaluated when a known left side
        // decides. Three-valued (Kleene): an unknown side decides nothing, unless the other side decides alone
        // (`unknown && false` is false), and then what the unknown side rested on is dropped
        Node::Bin(op @ (Op::And | Op::Or), a, b) => {
            let (and, mark) = (*op == Op::And, unknown.len());
            let (l, lu) = ev(a, ctx, warn, unknown, kleene)?;
            if !lu && truthy(&l) != and {
                return Ok((l, false));
            }
            let (r, ru) = ev(b, ctx, warn, unknown, kleene)?;
            let decided = kleene && lu && !ru && truthy(&r) != and;
            if decided {
                unknown.truncate(mark);
            }
            (if truthy(&l) == and { r } else { l }, (lu || ru) && !decided)
        }
        Node::Bin(op, a, b) => {
            let ((x, xu), (y, yu)) = (ev(a, ctx, warn, unknown, kleene)?, ev(b, ctx, warn, unknown, kleene)?);
            (Value::Bool(loose_eq(&x, &y) == (*op == Op::Eq)), xu || yu)
        }
        Node::Call(f, args) => call(f, args, ctx, warn, unknown, kleene)?,
    })
}

#[cfg(test)] // planning reads conditions with `eval_known`, values with `eval_value`
pub fn eval(src: &str, ctx: &Ctx) -> Result<Value, String> {
    eval_warn(src, ctx, &mut vec![])
}

/// `eval`, noting each missing secret or var once in `warn`, as `interpolate_warn` does.
#[cfg(test)]
pub fn eval_warn(src: &str, ctx: &Ctx, warn: &mut Vec<String>) -> Result<Value, String> {
    eval_known(src, ctx, warn, &mut vec![])
}

/// `eval_warn`, noting as well in `unknown` what the result rests on that GitHub may have otherwise: a missing secret
/// (`secret X missing`), a `github` or `github.event` field lkc doesn't fill (`github.event.x is null here`). The result
/// is unknown exactly when `unknown` gains a note: what an `&&` or `||` decided without it is dropped, and the right
/// side of one it didn't reach reads nothing.
pub fn eval_known(src: &str, ctx: &Ctx, warn: &mut Vec<String>, unknown: &mut Vec<String>) -> Result<Value, String> {
    ev(&parse(src)?, ctx, warn, unknown, true).map(|(v, _)| v)
}

/// `eval_known` for a value rather than a condition (a matrix, `runs-on`, text): `unknown` gains a note for every
/// unknown value it read, as no `&&` or `||` decides a value without it.
pub fn eval_value(src: &str, ctx: &Ctx, warn: &mut Vec<String>, unknown: &mut Vec<String>) -> Result<Value, String> {
    ev(&parse(src)?, ctx, warn, unknown, false).map(|(v, _)| v)
}

/// `contexts` of every `${{ }}` in the text `s`; what doesn't parse adds none.
pub fn text_contexts(s: &str) -> Vec<String> {
    let (mut out, mut rest) = (vec![], s);
    while let Ok(Some((_, e, post))) = split_expr(rest) {
        out.extend(contexts(e).unwrap_or_default());
        rest = post;
    }
    out
}

/// The context of every path in `src`, lowercased (`github`, `secrets`, ...), read or not: GitHub checks each against
/// the place of the expression.
pub fn contexts(src: &str) -> Result<Vec<String>, String> {
    fn walk(n: &Node, out: &mut Vec<String>) {
        match n {
            Node::Lit(_) => {}
            Node::Path(p) => out.push(p.split('.').next().unwrap_or("").to_ascii_lowercase()),
            Node::Not(x) => walk(x, out),
            Node::Bin(_, a, b) => [a, b].into_iter().for_each(|x| walk(x, out)),
            Node::Call(_, args) => args.iter().for_each(|x| walk(x, out)),
        }
    }
    let mut out = vec![];
    walk(&parse(src)?, &mut out);
    Ok(out)
}

fn parse(src: &str) -> Result<Node, String> {
    let mut p = Parser { toks: lex(src)?, at: 0 };
    let node = p.or()?;
    match p.toks.get(p.at) {
        None => Ok(node),
        Some(t) => Err(format!("unexpected {t:?}")),
    }
}

/// `before ${{ expr }} after` as (before, expr, after); the closing `}}` is the first one outside a string.
fn split_expr(s: &str) -> Result<Option<(&str, &str, &str)>, String> {
    let Some(a) = s.find("${{") else { return Ok(None) };
    let body = &s[a + 3..];
    let mut quoted = false;
    for (i, c) in body.char_indices() {
        match c {
            '\'' => quoted = !quoted,
            '}' if !quoted && body[i..].starts_with("}}") => return Ok(Some((&s[..a], &body[..i], &body[i + 2..]))),
            _ => {}
        }
    }
    Err("unterminated ${{".into())
}

/// The expression of a string that is nothing but one `${{ … }}`.
pub fn wrapped(s: &str) -> Option<&str> {
    match split_expr(s.trim()) {
        Ok(Some(("", e, ""))) => Some(e),
        _ => None,
    }
}

/// Replaces every `${{ … }}` in `s` with its value.
pub fn interpolate(s: &str, ctx: &Ctx) -> Result<String, String> {
    interpolate_warn(s, ctx, &mut vec![])
}

/// `interpolate`, noting each missing secret or var (substituted as empty) once in `warn` as `secret X was empty` or
/// `var X was empty`.
pub fn interpolate_warn(s: &str, ctx: &Ctx, warn: &mut Vec<String>) -> Result<String, String> {
    interpolate_known(s, ctx, warn, &mut vec![])
}

/// `interpolate_warn`, noting as well in `unknown` every value the text read that GitHub may have otherwise, as
/// `eval_value` does. Each such field, substituted as lkc has it (null, so `''`), is said in `warn` too:
/// `github.event.number is unknown here; substituted ''` (a missing secret already says `secret X was empty`).
pub fn interpolate_known(s: &str, ctx: &Ctx, warn: &mut Vec<String>, unknown: &mut Vec<String>) -> Result<String, String> {
    let (mut out, mut rest) = (String::new(), s);
    while let Some((pre, e, post)) = split_expr(rest)? {
        out += pre;
        let mut read = vec![];
        out += &text(&eval_value(e, ctx, warn, &mut read)?);
        for r in read {
            if !r.starts_with("secret ") {
                let w = format!("{} is unknown here; substituted ''", r.split(' ').next().unwrap_or(""));
                if !warn.contains(&w) {
                    warn.push(w);
                }
            }
            if !unknown.contains(&r) {
                unknown.push(r);
            }
        }
        rest = post;
    }
    Ok(out + rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx() -> Ctx {
        let mut c = Ctx::default();
        c.github.insert("ref".into(), json!("refs/pull/0/merge"));
        c.github.insert("event_name".into(), json!("pull_request"));
        c.matrix.insert("os".into(), json!("ubuntu-latest"));
        c.secrets.insert("TOKEN".into(), json!("s3"));
        c
    }

    #[test]
    fn and_or_return_operands() {
        let v = eval("startsWith(github.ref, 'refs/tags/') && 'a' || 'b'", &ctx()).unwrap();
        assert_eq!(v, json!("b"));
        assert_eq!(eval("github.event_name && 'a'", &ctx()).unwrap(), json!("a"));
        assert_eq!(eval("matrix.nope || 'fallback'", &ctx()).unwrap(), json!("fallback"));
    }

    #[test]
    fn from_json_gives_an_array() {
        assert_eq!(eval("fromJSON('[1,2]')", &ctx()).unwrap(), json!([1, 2]));
        assert!(eval("fromJSON('[')", &ctx()).unwrap_err().contains("fromJSON"));
    }

    #[test]
    fn interpolate_replaces_every_expression() {
        assert_eq!(interpolate("x-${{ matrix.os }}", &ctx()).unwrap(), "x-ubuntu-latest");
        assert_eq!(interpolate("${{ secrets.TOKEN }}/${{ secrets.MISSING }}|${{ '}}' }}", &ctx()).unwrap(), "s3/|}}");
        assert_eq!(interpolate("plain", &ctx()).unwrap(), "plain");
        assert!(interpolate("${{ matrix.os", &ctx()).is_err());
    }

    #[test]
    fn unsupported_parts_are_named() {
        assert!(eval("toJSON(x)", &ctx()).unwrap_err().contains("toJSON"));
        assert_eq!(eval("hashFiles('x') != ''", &ctx()).unwrap_err(), "hashFiles");
        for p in ["steps.a.outputs.b", "needs.a.result", "inputs.x", "job.status", "strategy.job-index"] {
            assert_eq!(eval(p, &ctx()).unwrap_err(), p);
        }
        assert!(eval("1 < 2", &ctx()).unwrap_err().contains('<'));
    }

    #[test]
    fn unreached_operands_are_not_evaluated() {
        assert_eq!(eval("true || steps.a.outputs.b", &ctx()).unwrap(), json!(true));
        assert_eq!(eval("false && steps.a.outputs.b", &ctx()).unwrap(), json!(false));
    }

    #[test]
    fn comparison_follows_github_coercion() {
        let c = ctx();
        assert_eq!(eval("github.EVENT_NAME == 'Pull_Request'", &c).unwrap(), json!(true));
        assert_eq!(eval("github.event.repository.private == ''", &c).unwrap(), json!(true)); // null == '' (both 0)
        assert_eq!(eval("!github.event.repository.private", &c).unwrap(), json!(true));
        assert_eq!(eval("'22' == 22", &c).unwrap(), json!(true));
        assert_eq!(eval("(matrix.os != 'macos-latest') && !(1 == 2)", &c).unwrap(), json!(true));
        assert_eq!(eval("contains(fromJSON('[\"a\",\"b\"]'), 'b')", &c).unwrap(), json!(true));
        assert_eq!(eval("contains(github.ref, 'PULL')", &c).unwrap(), json!(true));
    }

    #[test]
    fn truthiness() {
        for (v, t) in [(json!(null), false), (json!(false), false), (json!(0), false), (json!(""), false), (json!("0"), true), (json!([]), true), (json!("x"), true)] {
            assert_eq!(truthy(&v), t, "{v}");
        }
    }

    #[test]
    fn github_and_runner_allow_only_the_fields_lkc_provides() {
        let c = ctx();
        for p in ["github.token", "github.run_number", "github.run_id", "runner.temp", "runner.name"] {
            assert_eq!(eval(p, &c).unwrap_err(), p);
        }
        assert_eq!(eval("github.event.repository.private", &c).unwrap(), json!(null));
        assert_eq!(eval("github.SHA", &c).unwrap(), json!(null), "a known field this ctx lacks is null");
        for p in ["env.NOPE", "matrix.nope"] {
            assert_eq!(eval(p, &c).unwrap(), json!(null), "{p}");
        }
    }

    #[test]
    fn a_whole_secrets_github_or_runner_context_is_unsupported() {
        let c = ctx();
        for p in ["secrets", "github", "runner", "SECRETS"] {
            assert_eq!(eval(p, &c).unwrap_err(), p);
        }
        assert_eq!(interpolate("x ${{ secrets }}", &c).unwrap_err(), "secrets", "never the whole map");
        assert_eq!(eval("matrix", &c).unwrap(), json!({"os": "ubuntu-latest"}), "env and matrix still read whole");
    }

    /// A repo variable that isn't set reads as an empty string on GitHub; lkc says so once, as for a secret.
    #[test]
    fn vars_resolve_and_missing_ones_are_empty_with_a_warning() {
        let mut c = ctx();
        c.vars.insert("GATE".into(), json!("on"));
        let mut w = vec![];
        let s = interpolate_warn("${{ vars.GATE }}|${{ vars.gate }}|${{ vars.NOPE }}|${{ vars.NOPE }}", &c, &mut w).unwrap();
        assert_eq!((s.as_str(), w), ("on|on||", vec!["var NOPE was empty".to_string()]));
        let mut w = vec![];
        assert_eq!(eval_warn("vars.LH_GATE", &c, &mut w).unwrap(), json!(""), "GitHub's value for an unset var");
        assert_eq!(w, ["var LH_GATE was empty"]);
        for (e, want) in [("vars.NOPE == ''", true), ("vars.NOPE != ''", false), ("vars.NOPE == '1'", false), ("contains(vars.NOPE, 'a')", false), ("contains('abc', vars.NOPE)", true), ("startsWith(vars.NOPE, 'a')", false), ("startsWith('abc', vars.NOPE)", true)] {
            assert_eq!(eval(e, &c).unwrap(), json!(want), "{e}");
        }
        assert_eq!(eval("vars", &c).unwrap_err(), "vars", "never the whole map, as for secrets");
        assert_eq!(interpolate("x ${{ VARS }}", &c).unwrap_err(), "VARS");
    }

    /// `(truthy, what it rests on that lkc doesn't know)` of `e`.
    fn known(e: &str, c: &Ctx) -> (bool, Vec<String>) {
        let mut u = vec![];
        let v = eval_known(e, c, &mut vec![], &mut u).unwrap();
        (truthy(&v), u)
    }

    /// `&&` and `||` are three-valued (Kleene): an unknown side decides nothing, unless the other side decides alone,
    /// whatever the order. `unknown && false` is false, `unknown || true` is true; with true or false on the other side
    /// respectively, the result is unknown.
    #[test]
    fn and_or_are_three_valued() {
        let c = ctx();
        for u in ["secrets.NOPE == 'x'", "github.event.number == 1"] {
            for e in [format!("{u} && false"), format!("false && {u}"), format!("({u}) && 1 == 2")] {
                assert_eq!(known(&e, &c), (false, vec![]), "{e}");
            }
            for e in [format!("{u} || true"), format!("true || {u}"), format!("({u}) || 'a' == 'a'")] {
                assert_eq!(known(&e, &c), (true, vec![]), "{e}");
            }
            for e in [format!("{u} && true"), format!("true && {u}"), format!("{u} || false"), format!("false || {u}"), format!("!({u})"), format!("contains('x', {u})")] {
                assert!(!known(&e, &c).1.is_empty(), "{e}: unknown");
            }
        }
        assert_eq!(known("(secrets.NOPE == 'x' && false) || github.event.number == 1", &c).1, ["github.event.number is null here"], "only what the result rests on");
        assert!(!known("secrets.NOPE == ''", &c).1.is_empty(), "true here, but GitHub may have the secret");
    }

    /// A `pull_request` payload (opened, synchronize, reopened) has only `action`, `number`, `pull_request`,
    /// `repository`, `sender`, `before`, `after`, `organization`, `enterprise` and `installation`: any other
    /// `github.event` key is null on GitHub too. What lkc doesn't fill under those keys is unknown.
    #[test]
    fn event_keys_a_pull_request_payload_lacks_are_known_null() {
        let mut c = ctx();
        c.github.insert("event".into(), json!({"pull_request": {"draft": false}}));
        for p in ["github.event.head_commit.message", "github.event.inputs.debug", "github.event.label.name", "github.event.ref", "github.event.commits", "github.event.release.tag_name", "github.event.workflow_run.conclusion"] {
            assert_eq!(known(p, &c), (false, vec![]), "{p}");
        }
        assert_eq!(known("contains(github.event.head_commit.message, '[deploy]')", &c), (false, vec![]));
        for p in ["github.event.number", "github.event.action", "github.event.pull_request.title", "github.event.before", "github.event.organization.login", "github.event.sender.login", "github.event.repository.private"] {
            assert_eq!(known(p, &c), (false, vec![format!("{p} is null here")]), "{p}");
        }
        assert_eq!(known("github.event.pull_request.draft == false", &c), (true, vec![]));
    }

    /// `env` keys match exactly, as on GitHub's Linux and macOS runners (the runner's `env` context is a
    /// `CaseSensitiveDictionaryContextData` there): `env.foo` is not `FOO`, nor is an unknown mark or a missing key of
    /// another case. Context names, and every other context's property names, match in any case.
    #[test]
    fn env_keys_match_exactly() {
        let mut c = ctx();
        c.env.insert("FOO".into(), json!("x"));
        c.unknown_env.insert("TOKEN".into(), vec!["secret T missing".into()]);
        c.env.insert("TOKEN".into(), json!(""));
        assert_eq!(known("env.FOO == 'x' && ENV.FOO == 'x'", &c), (true, vec![]));
        assert_eq!(known("env.foo", &c), (false, vec![]), "null: another key");
        assert_eq!(known("env.token == ''", &c), (true, vec![]), "TOKEN's mark is not token's");
        assert_eq!(known("matrix.OS == 'ubuntu-latest' && secrets.token == 's3'", &c), (true, vec![]));
        c.env_open = vec!["{key} may come from x".into()];
        assert_eq!(known("env.foo", &c), (false, vec!["env.foo may come from x".to_string()]), "a key nothing set, so open");
    }

    /// A `github` field lkc lacks (`head_ref` off a branch, `base_ref` with no `origin/HEAD`) is unknown, never `''`.
    #[test]
    fn a_github_field_lkc_lacks_is_unknown() {
        let c = ctx();
        assert_eq!(known("github.head_ref == ''", &c), (true, vec!["github.head_ref is null here".to_string()]));
        assert_eq!(known("github.repository_owner == 'acme'", &c), (false, vec!["github.repository_owner is null here".to_string()]));
        assert_eq!(known("github.event_name == 'pull_request'", &c), (true, vec![]));
    }

    /// A missing secret is an empty string on GitHub, as an unset var is; lkc says so once.
    #[test]
    fn missing_secrets_are_empty_and_reported_once() {
        let mut w = vec![];
        let s = interpolate_warn("${{ secrets.TOKEN }}|${{ secrets.NOPE }}|${{ secrets.NOPE }}|${{ matrix.nope }}", &ctx(), &mut w).unwrap();
        assert_eq!(s, "s3|||");
        assert_eq!(w, ["secret NOPE was empty"]);
        let mut w = vec![];
        assert_eq!(eval_warn("secrets.NOPE", &ctx(), &mut w).unwrap(), json!(""), "GitHub's value for a missing secret");
        assert_eq!(w, ["secret NOPE was empty"]);
        assert_eq!(eval("secrets.NOPE == ''", &ctx()).unwrap(), json!(true));
    }
}
