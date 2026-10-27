//! Just enough YAML for CI workflow files: block maps and sequences, plain scalars (multi-line ones folded) and
//! one-line quoted ones, `|`/`>` block scalars (as values and as items, with a chomping indicator), one-level flow
//! `[a, b]` / `{a: b}`, comments, a `---` document start and a `...` document end. Everything becomes a JSON value
//! (scalars stay strings). What it can't read makes the whole parse `Null`, never a shorter document or a wrong value:
//! `lkc ci` would otherwise plan other steps and jobs than GitHub runs, and pass.
// ponytail: no anchors, aliases, tags, multi-document, multi-line quoted scalars, nested flow or compact sequences,
// indentation indicators; block scalars keep no trailing newline whatever their chomping. Workflows rarely use them,
// and `lkc ci` reports a workflow it can't parse as `unsupported-yaml`. Upgrade path: a YAML crate.

use serde_json::{Map, Value};

struct Line<'a> {
    ind: usize,
    text: String, // without indentation and trailing comment
    raw: &'a str,
}

fn strip_comment(s: &str) -> &str {
    let (mut sq, mut dq) = (false, false);
    let b = s.as_bytes();
    for (i, c) in s.char_indices() {
        match c {
            '\'' if !dq => sq = !sq,
            '"' if !sq => dq = !dq,
            '#' if !sq && !dq && (i == 0 || b[i - 1] == b' ' || b[i - 1] == b'\t') => return s[..i].trim_end(),
            _ => {}
        }
    }
    s.trim_end()
}

/// A `---` or `...` document marker: at column 0, a comment after it at most.
fn marker(raw: &str, m: &str) -> bool {
    raw.starts_with(m) && strip_comment(raw) == m
}

pub fn parse(src: &str) -> Value {
    let raws: Vec<&str> = src.lines().collect();
    // `...` ends the document; anything but blanks and comments after it is another one
    let end = raws.iter().position(|r| marker(r, "...")).unwrap_or(raws.len());
    if raws.iter().skip(end + 1).any(|r| !strip_comment(r.trim_start()).is_empty()) {
        return Value::Null;
    }
    let lines: Vec<Line> = raws[..end]
        .iter()
        .map(|raw| {
            let ind = raw.len() - raw.trim_start().len();
            Line { ind, text: strip_comment(raw.trim_start()).to_string(), raw }
        })
        .collect();
    let mut i = 0;
    skip_blank(&lines, &mut i);
    if lines.get(i).is_some_and(|l| marker(l.raw, "---")) {
        i += 1; // the document's start
    }
    // a second document (GitHub reads one), or content after the marker on its line
    if lines[i..].iter().any(|l| l.raw.starts_with("---") && (l.raw.trim_end() == "---" || l.raw[3..].starts_with([' ', '\t']))) {
        return Value::Null;
    }
    skip_blank(&lines, &mut i);
    if i >= lines.len() {
        return Value::Null;
    }
    let ind = lines[i].ind;
    let v = block(&lines, &mut i, ind);
    skip_blank(&lines, &mut i);
    // a line none of the rules below took is one they misread: everything after it would be missing
    if i != lines.len() { Value::Null } else { v }
}

/// What a rule returns for what it can't read: `parse` then gives `Null`, as every rule stops at `i` past the end.
fn fail(lines: &[Line], i: &mut usize) -> Value {
    *i = lines.len() + 1;
    Value::Null
}

fn skip_blank(lines: &[Line], i: &mut usize) {
    while *i < lines.len() && lines[*i].text.is_empty() {
        *i += 1;
    }
}

fn block(lines: &[Line], i: &mut usize, ind: usize) -> Value {
    skip_blank(lines, i);
    match lines.get(*i).map(|l| &l.text) {
        Some(t) if is_item(t) => seq(lines, i, ind),
        // a scalar on the lines under its key
        Some(t) if key_value(t).is_none() => {
            let t = t.clone();
            *i += 1;
            plain(lines, i, ind, &t)
        }
        _ => map(lines, i, ind, None),
    }
}

fn is_item(t: &str) -> bool {
    t == "-" || t.starts_with("- ")
}

fn seq(lines: &[Line], i: &mut usize, ind: usize) -> Value {
    let mut out = vec![];
    loop {
        skip_blank(lines, i);
        if *i >= lines.len() || lines[*i].ind != ind || !is_item(&lines[*i].text) {
            break;
        }
        let rest = lines[*i].text[1..].trim_start().to_string();
        let item_ind = ind + (lines[*i].text.len() - rest.len());
        if is_item(&rest) {
            return fail(lines, i); // `- - x`, a compact nested sequence
        } else if rest.is_empty() {
            *i += 1;
            skip_blank(lines, i);
            let child = lines.get(*i).map_or(ind + 2, |l| l.ind);
            out.push(if child > ind { block(lines, i, child) } else { Value::Null });
        } else if key_value(&rest).is_some() {
            // `- key: value` opens a map whose further keys sit at the column of `key`
            out.push(map(lines, i, item_ind, Some(rest)));
        } else {
            *i += 1;
            out.push(plain(lines, i, ind + 1, &rest));
        }
    }
    Value::Array(out)
}

fn key_value(t: &str) -> Option<(String, String)> {
    let (k, rest) = if let Some(q) = t.strip_prefix('"').and_then(|s| s.split_once('"')) {
        (q.0.to_string(), q.1)
    } else if let Some(q) = t.strip_prefix('\'').and_then(|s| s.split_once('\'')) {
        (q.0.to_string(), q.1)
    } else {
        let at = t.find(": ").or_else(|| t.strip_suffix(':').map(|s| s.len()))?;
        (t[..at].to_string(), &t[at..])
    };
    let v = rest.strip_prefix(':')?;
    (v.is_empty() || v.starts_with(' ')).then(|| (k.trim().to_string(), v.trim().to_string()))
}

/// `first`: the text after `- ` when the map starts on a sequence item's line.
fn map(lines: &[Line], i: &mut usize, ind: usize, mut first: Option<String>) -> Value {
    let mut out = Map::new();
    loop {
        let text = match first.take() {
            Some(t) => t,
            None => {
                skip_blank(lines, i);
                if *i >= lines.len() || lines[*i].ind != ind || is_item(&lines[*i].text) {
                    break;
                }
                lines[*i].text.clone()
            }
        };
        let Some((k, v)) = key_value(&text) else { break };
        *i += 1;
        let value = if v.starts_with('|') || v.starts_with('>') {
            block_scalar(lines, i, ind, &v)
        } else if v.is_empty() {
            skip_blank(lines, i);
            match lines.get(*i) {
                // GitHub style puts a key's sequence at the key's own indentation
                Some(l) if l.ind > ind || (l.ind == ind && is_item(&l.text)) => block(lines, i, l.ind),
                _ => Value::Null,
            }
        } else {
            plain(lines, i, ind + 1, &v)
        };
        out.insert(k, value);
    }
    Value::Object(out)
}

/// The `|` or `>` scalar whose `header` ends a line at indentation `ind`: the deeper lines after it, at the indentation
/// of the first. A header with an indentation indicator (`|2`) or anything but a chomping indicator fails the parse,
/// and so does a line less indented than the first.
fn block_scalar(lines: &[Line], i: &mut usize, ind: usize, header: &str) -> Value {
    if !matches!(&header[1..], "" | "-" | "+") {
        return fail(lines, i);
    }
    let mut body: Vec<&str> = vec![];
    let mut base = None;
    while *i < lines.len() && (lines[*i].raw.trim().is_empty() || lines[*i].ind > ind) {
        let raw = lines[*i].raw;
        if !raw.trim().is_empty() {
            let b = *base.get_or_insert(lines[*i].ind);
            if lines[*i].ind < b {
                return fail(lines, i); // YAML ends the scalar there, on a line nothing else can read
            }
            body.push(raw.get(b..).unwrap_or(raw.trim_start()));
        } else {
            body.push("");
        }
        *i += 1;
    }
    while body.last() == Some(&"") {
        body.pop();
    }
    if header.starts_with('|') {
        return Value::String(body.join("\n"));
    }
    // folded: a break between two lines that start with text is a space, or a `\n` per blank line between them; next
    // to a more-indented line, every break stays
    let (mut out, mut prev, mut blanks) = (String::new(), None::<&str>, 0);
    for l in body {
        if l.is_empty() {
            blanks += 1;
            continue;
        }
        out += &match prev {
            Some(p) if !p.starts_with([' ', '\t']) && !l.starts_with([' ', '\t']) && blanks == 0 => " ".to_string(),
            Some(p) if !p.starts_with([' ', '\t']) && !l.starts_with([' ', '\t']) => "\n".repeat(blanks),
            Some(_) => "\n".repeat(blanks + 1),
            None => "\n".repeat(blanks),
        };
        out += l;
        (prev, blanks) = (Some(l), 0);
    }
    Value::String(out)
}

/// The scalar that starts with `first` (a `|`/`>` block scalar's header, too) and, when it is plain, goes on over the
/// lines at column `min` or deeper, folded as YAML folds it: a line break becomes a space, each blank line between two
/// lines a `\n`. A comment or a `key:` line ends it, and is left unread, so the parse fails (YAML rejects both there);
/// so do the lines of a quoted scalar.
fn plain(lines: &[Line], i: &mut usize, min: usize, first: &str) -> Value {
    if first.starts_with(['|', '>']) {
        // not plain: a block scalar (`- |`), whose lines sit deeper than what holds it
        return block_scalar(lines, i, min.saturating_sub(1), first);
    }
    let mut s = first.to_string();
    let (mut j, mut gap) = (*i, 0);
    while let Some(l) = lines.get(j).filter(|_| !first.starts_with(['"', '\'', '[', '{'])) {
        if l.raw.trim().is_empty() {
            gap += 1;
        } else if l.ind < min || l.text.is_empty() || key_value(&l.text).is_some() {
            break;
        } else {
            s += &if gap > 0 { "\n".repeat(gap) } else { " ".into() };
            s += &l.text;
            (gap, *i) = (0, j + 1);
        }
        j += 1;
    }
    scalar(&s)
}

fn scalar(v: &str) -> Value {
    let v = v.trim();
    if let Some(inner) = v.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Value::Array(inner.split(',').map(str::trim).filter(|s| !s.is_empty()).map(scalar).collect());
    }
    if let Some(inner) = v.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let mut m = Map::new();
        for part in inner.split(',') {
            if let Some((k, val)) = part.split_once(':') {
                m.insert(k.trim().to_string(), scalar(val));
            }
        }
        return Value::Object(m);
    }
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            return Value::String(v[1..v.len() - 1].to_string());
        }
    }
    Value::String(v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_workflow_subset() {
        let y = parse(
            "name: CI # pipeline\non:\n  push:\n    branches: [main]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    services:\n      postgres:\n        image: postgres:15-alpine\n        env:\n          POSTGRES_PASSWORD: password\n        ports:\n          - 5432:5432\n        options: >-\n          --health-cmd pg_isready\n          --health-retries 5\n    env:\n      DATABASE_URL: \"postgresql://postgres:password@localhost:5432/db?schema=public\"\n      URL_WITH_HASH: http://x/#frag\n    steps:\n    - uses: actions/checkout@v4\n    - name: Setup DB\n      run: npm run db:test:setup\n    - run: |\n        npm test\n        # comment kept in scripts\n        echo done\n",
        );
        let job = &y["jobs"]["test"];
        assert_eq!(job["services"]["postgres"]["image"], "postgres:15-alpine");
        assert_eq!(job["services"]["postgres"]["ports"][0], "5432:5432");
        assert_eq!(job["services"]["postgres"]["options"], "--health-cmd pg_isready --health-retries 5");
        assert_eq!(job["env"]["DATABASE_URL"], "postgresql://postgres:password@localhost:5432/db?schema=public");
        assert_eq!(job["env"]["URL_WITH_HASH"], "http://x/#frag");
        assert_eq!(job["steps"][1]["name"], "Setup DB");
        assert_eq!(job["steps"][1]["run"], "npm run db:test:setup");
        assert_eq!(job["steps"][2]["run"], "npm test\n# comment kept in scripts\necho done");
        assert_eq!(y["on"]["push"]["branches"][0], "main");
    }

    /// A plain scalar wrapped onto more-indented lines is one value, folded as YAML folds it; nothing after it is lost.
    #[test]
    fn plain_scalars_fold_their_continuation_lines() {
        let y = parse("a: one\n  two\n\n  three\nb:\n- x\n  y\n- z\nc:\n  wrapped\n  under its key\nd: 1\n");
        assert_eq!(y["a"], "one two\nthree");
        assert_eq!(y["b"], serde_json::json!(["x y", "z"]));
        assert_eq!(y["c"], "wrapped under its key");
        assert_eq!(y["d"], "1");
    }

    /// `- |` and `- >` items are block scalars, as after a key; never `| …` text.
    #[test]
    fn block_scalar_sequence_items() {
        let y = parse("a:\n  - |\n    one\n    two\n  - >\n    ./x.sh\n    --flag\n  - plain\nb: 1\n");
        assert_eq!(y["a"], serde_json::json!(["one\ntwo", "./x.sh --flag", "plain"]));
        assert_eq!(y["b"], "1");
    }

    /// `...` ends the document, a block scalar too; only blanks and comments may follow it.
    #[test]
    fn a_document_end_marker_ends_the_document() {
        assert_eq!(parse("a: 1\n...\n"), serde_json::json!({"a": "1"}));
        assert_eq!(parse("a: 1\nb: |\n  x\n...\n  # not read\n"), serde_json::json!({"a": "1", "b": "x"}));
        assert_eq!(parse("a: 1\nb: |\n  x\n...\n  not: read\n"), Value::Null, "a document lkc doesn't read");
    }

    /// Folded scalars fold as YAML does: a break between two lines that start with text is a space, or one `\n` per
    /// blank line between them; a more-indented line keeps every break around it.
    #[test]
    fn folded_scalars_keep_the_breaks_yaml_keeps() {
        let y = parse("run: >\n  docker run\n    --rm\n    image\nb: 1\n");
        assert_eq!(y["run"], "docker run\n  --rm\n  image", "GitHub runs `docker run` alone");
        assert_eq!(parse("a: >\n  one\n  two\n\n  three\n\n\n  four\n")["a"], "one two\nthree\n\nfour");
        assert_eq!(parse("a:\n  - >\n    p\n\n    q\n")["a"][0], "p\nq");
        let y = parse("a: >-\n\n  folded\n  line\n\n  next\n  line\n    * bullet\n\n    * list\n    * lines\n\n  last\n  line\n");
        assert_eq!(y["a"], "\nfolded line\nnext line\n  * bullet\n\n  * list\n  * lines\n\nlast line", "the YAML spec's example");
    }

    /// A block scalar header is `|` or `>` and a chomping indicator at most; `|-`, `>+` and a comment after it are read.
    #[test]
    fn block_scalar_headers_with_a_chomping_indicator_are_read() {
        assert_eq!(parse("a: |-\n  x\n  y\nb: >+ # c\n  z\n"), serde_json::json!({"a": "x\ny", "b": "z"}));
        assert_eq!(parse("a: 1\n... # end\n"), serde_json::json!({"a": "1"}));
        assert_eq!(parse("--- # one document\na: 1\n...\n# after\n\n"), serde_json::json!({"a": "1"}));
    }

    /// What this parser can't read makes the whole parse fail, never a wrong value: an indentation indicator (`|2`), a
    /// header with anything else, a block scalar line less indented than its first, a nested compact sequence
    /// (`- - x`), a document after `...` or `---` (GitHub reads one).
    #[test]
    fn what_it_cannot_read_is_null_not_a_wrong_value() {
        for src in [
            "a:\n  - |2\n      indented\n    base\nb: 1\n",
            "a: >1\n x\nb: 1\n",
            "a: |2-\nb: 1\n",
            "a:\n  - |foo\n    bar\nb: 1\n",
            "a: |\n    four\n  two\nb: 1\n",
            "a:\n  - - |\n      one\n    - two\n  - three\nb: 1\n",
            "a:\n  - - x\nb: 1\n",
            "a: 1\n...\nb: 2\n",
            "a: 1\n...\n---\nb: 2\n",
            "a: 1\n---\nb: 2\n",
            "a: |\n  x\n---\nb: 2\n",
        ] {
            assert_eq!(parse(src), Value::Null, "{src:?}");
        }
    }

    /// What this parser can't read makes the whole parse fail, never a shorter document: a multi-line quoted scalar,
    /// a comment inside a plain one, a `key:` under a scalar.
    #[test]
    fn what_it_cannot_read_fails_the_whole_parse() {
        for src in ["a: \"one\n  two\"\nb: 1\n", "a: one\n  # note\n  two\nb: 1\n", "a: one\n  b: 2\nc: 1\n", "a:\n  - x\n   y: 1\nb: 1\n"] {
            assert_eq!(parse(src), Value::Null, "{src:?}");
        }
    }
}
