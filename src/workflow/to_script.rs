//! A workflow of steps written out as a script that does the same (see `docs/script-builder.md`):
//! the editor's one-way "Turn into a script". `{{x}}` becomes `${x}` in text and `x` where it is
//! the whole value; what fills a shell command goes through `quoted(..)`, as the step engine quotes
//! it. A step that binds a name becomes `let name = …`; the last step's value is the script's.
//!
//! Two things are not the same: a `parallel` step's branches run one after another, and a `try`
//! does not wait between attempts. The script says so where it does it.

use std::fmt::Write;

use serde_json::{Map, Value};

use super::definition::{
    CODE, DECIDE, Definition, FLOW, FOR_EACH, GENERATE, IF, PARALLEL, SET, STOP, SWITCH, Step,
    TOOL, TRY, WAIT, WHILE, map_of_fields,
};
use super::template::find_refs;

/// The script for `def`'s steps. Its inputs and the rest stay as they are.
pub fn convert(def: &Definition) -> String {
    let mut w = Writer::default();
    w.block(&def.steps, 0, true);
    w.out
}

#[derive(Default)]
struct Writer {
    out: String,
    /// Names made up for loops' results, so two do not clash.
    made: usize,
}

/// A path written as a Rhai expression: `a.b.0` is `a.b[0]`, `a.x-y` is `a["x-y"]`.
fn path(p: &str) -> String {
    let mut parts = p.split('.');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        if part.chars().all(|c| c.is_ascii_digit()) {
            let _ = write!(out, "[{part}]");
        } else if part.chars().all(|c| c.is_alphanumeric() || c == '_') {
            let _ = write!(out, ".{part}");
        } else {
            let _ = write!(out, "[{part:?}]");
        }
    }
    out
}

/// Text written into a Rhai template string: backticks and `${` escaped.
fn literal(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace("${", "$\\{")
}

/// A reference as an expression.
fn reference(r: &super::template::Ref) -> String {
    if r.expr {
        format!("({})", r.path.trim())
    } else {
        path(&r.path)
    }
}

/// Text with `{{…}}` in it as a Rhai expression: a plain string, the value itself when the text is
/// only one reference, or a template string.
fn text_expr(text: &str) -> String {
    let refs = find_refs(text);
    match refs.as_slice() {
        [] => format!("{text:?}"),
        [only] if only.start == 0 && only.end == text.len() => reference(only),
        _ => {
            let mut out = String::from("`");
            let mut last = 0;
            for r in &refs {
                out.push_str(&literal(&text[last..r.start]));
                let _ = write!(out, "${{{}}}", reference(r));
                last = r.end;
            }
            out.push_str(&literal(&text[last..]));
            out.push('`');
            out
        }
    }
}

/// A shell command with `{{…}}` in it, each value quoted for the shell where it sits: outside
/// quotes as one word, inside quotes escaped for them.
fn shell_expr(text: &str) -> String {
    let refs = find_refs(text);
    if refs.is_empty() {
        return format!("{text:?}");
    }
    let mut out = String::from("`");
    let mut last = 0;
    let mut quote: Option<char> = None;
    for r in &refs {
        let lit = &text[last..r.start];
        let mut chars = lit.chars();
        while let Some(c) = chars.next() {
            quote = match (quote, c) {
                (None | Some('"'), '\\') => {
                    chars.next();
                    quote
                }
                (None, '\'' | '"') => Some(c),
                (Some(q), c) if q == c => None,
                (q, _) => q,
            };
        }
        out.push_str(&literal(lit));
        match quote {
            Some(q) => {
                let _ = write!(out, "${{quoted({}, {:?})}}", reference(r), q.to_string());
            }
            None => {
                let _ = write!(out, "${{quoted({})}}", reference(r));
            }
        }
        last = r.end;
    }
    out.push_str(&literal(&text[last..]));
    out.push('`');
    out
}

/// A JSON value with `{{…}}` in its strings, as a Rhai expression.
fn value_expr(v: &Value) -> String {
    match v {
        Value::String(s) => text_expr(s),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(value_expr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(m) => map_expr(m, false),
        Value::Null => "()".to_owned(),
        other => other.to_string(),
    }
}

/// A key as Rhai writes it in a map.
fn key(k: &str) -> String {
    if k.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !k.starts_with(|c: char| c.is_ascii_digit())
    {
        k.to_owned()
    } else {
        format!("{k:?}")
    }
}

fn map_expr(m: &Map<String, Value>, shell: bool) -> String {
    if m.is_empty() {
        return "#{}".to_owned();
    }
    let fields = m
        .iter()
        .map(|(k, v)| match (shell, k.as_str(), v) {
            (true, "command", Value::String(s)) => format!("{}: {}", key(k), shell_expr(s)),
            _ => format!("{}: {}", key(k), value_expr(v)),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("#{{ {fields} }}")
}

/// How a script calls a tool by its real name.
fn callee(tool: &str) -> (String, bool) {
    match tool
        .strip_prefix(crate::mcp::PREFIX)
        .and_then(|r| r.split_once("__"))
    {
        Some((server, t)) if t.chars().all(|c| c.is_alphanumeric() || c == '_') => {
            (format!("mcp::{server}::{t}"), false)
        }
        Some(_) => (format!("tool({tool:?}, "), true),
        None => (tool.to_owned(), false),
    }
}

/// A case's `when`, an expression, compared as written.
fn when_expr(when: &str) -> String {
    format!("({})", when.trim())
}

impl Writer {
    fn line(&mut self, depth: usize, text: &str) {
        for l in text.lines() {
            let _ = writeln!(self.out, "{}{l}", "    ".repeat(depth));
        }
    }

    fn fresh(&mut self, base: &str) -> String {
        self.made += 1;
        format!("{base}_{}", self.made)
    }

    /// The steps in order; `last` leaves the final step's value as the block's.
    fn block(&mut self, steps: &[Step], depth: usize, last: bool) {
        for (i, s) in steps.iter().enumerate() {
            let tail = last && i + 1 == steps.len();
            self.step(s, depth, tail);
        }
    }

    /// The steps written straight into the block they are in, so what they bind is in sight after
    /// them (a loop's condition reads it). The name the last one's value is under.
    fn block_into(&mut self, steps: &[Step], depth: usize) -> String {
        let Some((last, rest)) = steps.split_last() else {
            return "()".to_owned();
        };
        self.block(rest, depth, false);
        let mut last = last.clone();
        let name = Self::bound(&last).unwrap_or_else(|| {
            let n = self.fresh("round");
            last.bind = Some(n.clone());
            n
        });
        self.step(&last, depth, false);
        name
    }

    /// The name a step's value is under, when it has one.
    fn bound(s: &Step) -> Option<String> {
        s.bind.clone().filter(|b| !b.trim().is_empty())
    }

    /// `let b = expr;`, or `expr;`, or as the block's value `expr`.
    fn emit(&mut self, s: &Step, depth: usize, tail: bool, expr: &str) {
        match (Self::bound(s), tail) {
            (Some(b), true) => {
                self.line(depth, &format!("let {b} = {expr};"));
                self.line(depth, &b);
            }
            (Some(b), false) => self.line(depth, &format!("let {b} = {expr};")),
            (None, true) => self.line(depth, expr),
            (None, false) => self.line(depth, &format!("{expr};")),
        }
    }

    fn step(&mut self, s: &Step, depth: usize, tail: bool) {
        if let Some(notes) = s.notes.as_deref().filter(|n| !n.trim().is_empty()) {
            for l in notes.lines() {
                self.line(depth, &format!("// {l}"));
            }
        }
        match s.kind.as_str() {
            TOOL => {
                let tool = s.tool.clone().unwrap_or_default();
                let mut args = s.args.clone().unwrap_or_default();
                if !s.reply.is_empty() {
                    args.insert("reply".to_owned(), Value::Object(map_of_fields(&s.reply)));
                }
                let map = map_expr(&args, tool == crate::tools::SHELL);
                let call = match callee(&tool) {
                    (open, true) => format!("{open}{map})"),
                    (name, false) => format!("{name}({map})"),
                };
                self.emit(s, depth, tail, &call);
            }
            GENERATE => {
                let text = s.instruction.clone().unwrap_or_default();
                let refs = find_refs(&text);
                let mut shown = String::new();
                let mut data = Vec::new();
                let mut last = 0;
                for r in &refs {
                    shown.push_str(&text[last..r.start]);
                    let _ = write!(shown, "«{}»", r.path.trim());
                    data.push(format!("{:?}: {}", r.path.trim(), reference(r)));
                    last = r.end;
                }
                shown.push_str(&text[last..]);
                let data = if data.is_empty() {
                    String::new()
                } else {
                    format!(", #{{ {} }}", data.join(", "))
                };
                let call = if s.reply.is_empty() {
                    format!("generate({shown:?}{data})")
                } else {
                    let data = if data.is_empty() { ", ()" } else { &data };
                    let reply = map_expr(&map_of_fields(&s.reply), false);
                    format!("generate({shown:?}{data}, {reply})")
                };
                self.emit(s, depth, tail, &call);
            }
            DECIDE => {
                let input = s.input.as_deref().map_or("()".to_owned(), text_expr);
                let options = s
                    .options
                    .iter()
                    .map(|o| format!("{o:?}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = s.question.clone().unwrap_or_default();
                self.emit(
                    s,
                    depth,
                    tail,
                    &format!("decide({q:?}, [{options}], {input})"),
                );
            }
            SET => {
                let values = s.values.clone().unwrap_or_default();
                for (k, expr) in &values {
                    self.line(depth, &format!("let {k} = {};", expr.trim()));
                }
                let all = values
                    .keys()
                    .map(|k| format!("{}: {k}", key(k)))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.emit(s, depth, tail, &format!("#{{ {all} }}"));
            }
            CODE => {
                let src = s.script.clone().unwrap_or_default();
                self.emit(s, depth, tail, &format!("{{\n{}\n}}", indent(&src)));
            }
            FLOW => {
                let name = s.workflow.clone().unwrap_or_default();
                let inputs = s.inputs.clone().unwrap_or_default();
                let call = if inputs.is_empty() {
                    format!("run_flow({name:?})")
                } else {
                    format!("run_flow({name:?}, {})", map_expr(&inputs, false))
                };
                self.emit(s, depth, tail, &call);
            }
            WAIT => {
                let call = match (s.seconds, s.approve.as_deref()) {
                    (Some(n), _) => format!("wait({n})"),
                    (None, Some(text)) => format!("ask({})", text_expr(text)),
                    (None, None) => "()".to_owned(),
                };
                self.emit(s, depth, tail, &call);
            }
            IF => {
                let cond = s.cond.clone().unwrap_or_else(|| "false".into());
                self.container(s, depth, tail, |w, d| {
                    w.line(d, &format!("if {} {{", cond.trim()));
                    w.block(&s.then, d + 1, true);
                    if s.otherwise.is_empty() {
                        w.line(d, "}");
                    } else {
                        w.line(d, "} else {");
                        w.block(&s.otherwise, d + 1, true);
                        w.line(d, "}");
                    }
                });
            }
            SWITCH => {
                let on = s.on.clone().unwrap_or_default();
                self.container(s, depth, tail, |w, d| {
                    let subject = w.fresh("on");
                    let i = d + 1;
                    w.line(d, "{");
                    w.line(i, &format!("let {subject} = {};", on.trim()));
                    if s.all {
                        // Every case that matches runs, in order; the default only when none does.
                        let hit = w.fresh("matched");
                        w.line(i, &format!("let {hit} = false;"));
                        for c in &s.cases {
                            w.line(i, &format!("if {subject} == {} {{", when_expr(&c.when)));
                            w.line(i + 1, &format!("{hit} = true;"));
                            w.block(&c.steps, i + 1, false);
                            w.line(i, "}");
                        }
                        if !s.default.is_empty() {
                            w.line(i, &format!("if !{hit} {{"));
                            w.block(&s.default, i + 1, false);
                            w.line(i, "}");
                        }
                    } else {
                        for (n, c) in s.cases.iter().enumerate() {
                            let head = if n == 0 { "if" } else { "} else if" };
                            w.line(i, &format!("{head} {subject} == {} {{", when_expr(&c.when)));
                            w.block(&c.steps, i + 1, true);
                        }
                        if !s.default.is_empty() {
                            w.line(i, if s.cases.is_empty() { "{" } else { "} else {" });
                            w.block(&s.default, i + 1, true);
                        }
                        if !s.cases.is_empty() || !s.default.is_empty() {
                            w.line(i, "}");
                        }
                    }
                    w.line(d, "}");
                });
            }
            FOR_EACH => {
                let over = s.over.clone().unwrap_or_else(|| "[]".into());
                let item = s
                    .item
                    .clone()
                    .filter(|i| !i.trim().is_empty())
                    .unwrap_or_else(|| "item".into());
                let results = Self::bound(s).unwrap_or_else(|| self.fresh("results"));
                let go_on = s.on_error.as_deref().is_some_and(|e| e != STOP);
                self.line(depth, &format!("let {results} = [];"));
                self.line(depth, &format!("for ({item}, index) in {} {{", over.trim()));
                let body_depth = if go_on {
                    self.line(depth + 1, "try {");
                    depth + 2
                } else {
                    depth + 1
                };
                let round = self.block_into(&s.steps, body_depth);
                let collected = s
                    .collect
                    .as_deref()
                    .filter(|c| !c.trim().is_empty())
                    .map_or(round.clone(), |c| c.trim().to_owned());
                self.line(body_depth, &format!("{results}.push({collected});"));
                if go_on {
                    self.line(depth + 1, "} catch (error) { }");
                }
                self.line(depth, "}");
                if tail {
                    self.line(depth, &results);
                }
            }
            WHILE => {
                let cond = s.cond.clone().unwrap_or_else(|| "false".into());
                let max = s.max.unwrap_or(super::definition::DEFAULT_ROUNDS);
                let results = Self::bound(s).unwrap_or_else(|| self.fresh("results"));
                self.line(depth, &format!("let {results} = [];"));
                self.line(depth, "let index = 0;");
                self.line(depth, "loop {");
                self.line(
                    depth + 1,
                    &format!(
                        "if index >= {max} {{ throw \"it ran {max} rounds and did not stop\"; }}"
                    ),
                );
                let round = self.block_into(&s.steps, depth + 1);
                self.line(depth + 1, &format!("{results}.push({round});"));
                self.line(depth + 1, "index += 1;");
                self.line(depth + 1, &format!("if !({}) {{ break; }}", cond.trim()));
                self.line(depth, "}");
                if tail {
                    self.line(depth, &results);
                }
            }
            TRY => {
                let retries = s.retries.unwrap_or(0);
                let result = Self::bound(s).unwrap_or_else(|| self.fresh("tried"));
                let attempt = self.fresh("attempt");
                if s.backoff_ms.is_some_and(|b| b > 0) {
                    self.line(
                        depth,
                        "// The steps waited between attempts; a script tries again at once.",
                    );
                }
                self.line(depth, &format!("let {result} = ();"));
                self.line(depth, &format!("let {attempt} = 0;"));
                self.line(depth, "loop {");
                self.line(depth + 1, "try {");
                self.line(depth + 2, &format!("{result} = {{"));
                self.block(&s.steps, depth + 3, true);
                self.line(depth + 2, "};");
                self.line(depth + 2, "break;");
                self.line(depth + 1, "} catch (error) {");
                self.line(depth + 2, &format!("{attempt} += 1;"));
                self.line(depth + 2, &format!("if {attempt} > {retries} {{"));
                if s.catch.is_empty() {
                    self.line(depth + 3, "throw error;");
                } else {
                    self.line(depth + 3, &format!("{result} = {{"));
                    self.block(&s.catch, depth + 4, true);
                    self.line(depth + 3, "};");
                    self.line(depth + 3, "break;");
                }
                self.line(depth + 2, "}");
                self.line(depth + 1, "}");
                self.line(depth, "}");
                if tail {
                    self.line(depth, &result);
                }
            }
            PARALLEL => {
                let result = Self::bound(s).unwrap_or_else(|| self.fresh("branches"));
                self.line(
                    depth,
                    "// The branches ran at once; in a script they run one after another.",
                );
                self.line(depth, &format!("let {result} = #{{}};"));
                for b in &s.branches {
                    self.line(depth, &format!("{result}[{:?}] = {{", b.name));
                    self.block(&b.steps, depth + 1, true);
                    self.line(depth, "};");
                }
                if tail {
                    self.line(depth, &result);
                }
            }
            other => self.line(
                depth,
                &format!("// a {other} step could not be written as code"),
            ),
        }
    }

    /// An `if` or `switch`, whose value is its branch's: bound as `let b = if …;` when it binds.
    fn container(
        &mut self,
        s: &Step,
        depth: usize,
        tail: bool,
        body: impl FnOnce(&mut Writer, usize),
    ) {
        let start = self.out.len();
        body(self, depth);
        let written = self.out.split_off(start);
        let expr = written
            .trim_end()
            .trim_start_matches(&"    ".repeat(depth))
            .to_owned();
        match (Self::bound(s), tail) {
            (Some(b), _) => {
                self.line(depth, &format!("let {b} = {expr};"));
                if tail {
                    self.line(depth, &b);
                }
            }
            (None, _) => self.out.push_str(&written),
        }
    }
}

fn indent(src: &str) -> String {
    src.lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::workflow::engine::{self, Env, ToolOutcome, Usage};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    /// Runs a definition with a shell that answers with its command, and the model always "yes".
    fn run(def: &Definition) -> engine::Outcome {
        let tool = |name: &str, args: &Value, _: Option<&str>| match name {
            "shell" => ToolOutcome {
                value: json!({"exit_code": 0, "stdout": args["command"], "stderr": ""}),
                ..ToolOutcome::default()
            },
            other => ToolOutcome {
                value: json!(format!("{other} done")),
                ..ToolOutcome::default()
            },
        };
        let model = |_: &str, msg: &str| -> engine::Answer {
            let reply = if msg.starts_with("QUESTION") {
                "yes"
            } else {
                "written"
            };
            Ok((reply.into(), Usage::default()))
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let flow = |_: &str| None;
        let env = Env {
            tool: &tool,
            model: &model,
            cancel: &cancel,
            flow: &flow,
            progress: None,
        };
        let inputs = engine::bind_inputs(def, &Map::new()).unwrap();
        engine::execute(def, &inputs, &env)
    }

    fn both(steps: Value) -> (String, String, String) {
        let def: Definition = serde_json::from_value(json!({
            "inputs": {"who": {"type": "string", "default": "o'brien"}},
            "steps": steps
        }))
        .unwrap();
        let steps_out = run(&def);
        assert_eq!(
            steps_out.ending,
            engine::Ending::Succeeded,
            "{:?}",
            steps_out.ending
        );
        let script = convert(&def);
        let as_script = Definition {
            script: script.clone(),
            steps: Vec::new(),
            ..def
        };
        let script_out = run(&as_script);
        assert_eq!(
            script_out.ending,
            engine::Ending::Succeeded,
            "{script}\n{:?}",
            script_out.ending
        );
        (steps_out.output, script_out.output, script)
    }

    #[test]
    fn a_script_from_steps_gives_what_the_steps_gave() {
        let (a, b, src) = both(json!([
            {"id": "say", "kind": "tool", "tool": "shell", "args": {"command": "echo {{inputs.who}} \"x {{inputs.who}}\""}, "bind": "said"},
            {"id": "n", "kind": "set", "values": {"count": "3"}, "bind": "vals"},
            {"id": "pick", "kind": "if", "cond": "vals.count > 2", "then": [
                {"id": "big", "kind": "code", "script": "\"big \" + vals.count"}
            ], "else": [
                {"id": "small", "kind": "code", "script": "\"small\""}
            ], "bind": "size"},
            {"id": "each", "kind": "for_each", "over": "[1, 2]", "steps": [
                {"id": "dbl", "kind": "code", "script": "item * 2"}
            ], "bind": "doubled"},
            {"id": "sw", "kind": "switch", "on": "size", "cases": [{"when": "\"big 3\"", "steps": [
                {"id": "w", "kind": "generate", "instruction": "Say {{size}}"}
            ]}], "bind": "sw"},
            {"id": "ok", "kind": "decide", "question": "Good?", "options": ["yes", "no"], "input": "{{sw}}", "bind": "ok"},
            {"id": "end", "kind": "code", "script": "said.stdout + \"|\" + size + \"|\" + doubled.len() + \"|\" + ok"}
        ]));
        assert_eq!(a, b, "{src}");
        assert!(src.contains("quoted(inputs.who)"), "{src}");
    }

    #[test]
    fn reply_fields_are_written_as_a_reply_map() {
        let def: Definition = serde_json::from_value(json!({
            "steps": [
                {"id": "g", "kind": "generate", "instruction": "Rate",
                 "reply": [{"name": "n", "kind": "number"},
                           {"name": "p", "kind": "choice", "options": ["a", "b"]}]},
                {"id": "d", "kind": "tool", "tool": "delegate",
                 "args": {"agent": "Ann", "task": "t"},
                 "reply": [{"name": "due", "optional": true}]}
            ]
        }))
        .unwrap();
        let src = convert(&def);
        assert!(
            crate::workflow::script::parse_problems(&src).is_empty(),
            "{src}"
        );
        assert!(
            src.contains(r#"generate("Rate", (), #{ n: "number", p: ["a", "b"] })"#),
            "{src}"
        );
        assert!(src.contains(r#"reply: #{ due: "text?" }"#), "{src}");
    }

    #[test]
    fn loops_tries_and_waits_are_written_as_code_that_parses() {
        let def: Definition = serde_json::from_value(json!({
            "steps": [
                {"id": "t", "kind": "try", "retries": 2, "steps": [
                    {"id": "x", "kind": "tool", "tool": "mcp__gh__get-one", "args": {"id": 1}}
                ], "catch": [{"id": "c", "kind": "code", "script": "error"}]},
                {"id": "w", "kind": "while", "cond": "index < 2", "max": 5, "steps": [
                    {"id": "p", "kind": "tool", "tool": "mcp__gh__list", "args": {}}
                ]},
                {"id": "p2", "kind": "parallel", "branches": [{"name": "a", "steps": [
                    {"id": "q", "kind": "wait", "approve": "Go {{index}}?"}
                ]}]},
                {"id": "f", "kind": "flow", "workflow": "Other", "inputs": {"n": "{{= 1 + 1}}"}}
            ]
        }))
        .unwrap();
        let src = convert(&def);
        assert!(
            crate::workflow::script::parse_problems(&src).is_empty(),
            "{src}"
        );
        for want in [
            "tool(\"mcp__gh__get-one\"",
            "mcp::gh::list(#{})",
            "ask(`Go ${index}?`)",
            "run_flow(\"Other\", #{ n: (1 + 1) })",
            "one after another",
        ] {
            assert!(src.contains(want), "{want} in:\n{src}");
        }
    }

    #[test]
    fn every_example_workflow_becomes_a_script_that_parses_and_checks() {
        use crate::workflow::script_check::{self, Known, ToolInfo, Ty};
        let result = |t: &str| script_check::builtin_result(t).unwrap_or(Ty::Any);
        for ex in crate::workflow::examples::all() {
            let tools: Vec<ToolInfo> = crate::workflow::definition::STEP_TOOLS
                .iter()
                .map(|t| (*t).to_owned())
                .chain(crate::workflow::definition::tools_used(&ex.definition))
                .map(|name| ToolInfo {
                    name,
                    description: String::new(),
                    schema: json!({}),
                })
                .collect();
            let src = convert(&ex.definition);
            let inputs = Ty::Obj(
                ex.definition
                    .inputs
                    .keys()
                    .map(|k| (k.clone(), Ty::Any))
                    .collect(),
                true,
            );
            let known = Known {
                tools: &tools,
                result: &result,
                inputs,
                message: false,
            };
            let found = script_check::check(&src, &known).problems;
            assert!(found.is_empty(), "{}: {found:#?}\n{src}", ex.name);
        }
    }
}
