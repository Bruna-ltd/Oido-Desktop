//! `make_script`: a model writes a script workflow to run again from what the person wants done,
//! with only the tools that matter, and it is tested and judged before it is saved (see
//! `docs/script-builder.md`, P4). What is here needs no app: the app's side hands it its model,
//! TypeSafe and the test run.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::definition::{Input, STEP_TOOLS};
use super::engine::{Ending, Outcome};
use super::script_ai;
use super::script_check::{self, Known, Problem, ToolInfo, Ty};

/// A tool is kept for the writer when TypeSafe thinks it helps at least this much.
pub const KEEP: f64 = 0.5;
/// A test run passes when the judge thinks it does the goal at least this much.
pub const PASS: f64 = 0.7;
/// Times a script is written, tested and judged before giving up.
pub const ROUNDS: usize = 3;
/// Tries within one round to get code the check finds nothing wrong with.
const TRIES: usize = 3;
/// The most question text in one TypeSafe request while picking tools: the goal is read once and
/// every tool is a question over it, so a few hundred fit (the request limit is 64k tokens).
const BATCH_CHARS: usize = 60_000;
/// The most of a tool's description put in its question.
const ABOUT: usize = 300;
/// What a faked call gives in the test, so the judge and the writer can tell it was not made.
pub const FAKED: &str = "[test: not run, because it would change something]";
/// The most of each call's output the writer is shown in a [`report`]: enough to see a page's shape.
pub const FOR_WRITER: usize = 1500;
/// The most the judge and the agent are shown: what came out matters to them, not the page.
pub const FOR_JUDGE: usize = 300;
/// The most of the run's result a report shows.
const RESULT: usize = 3000;

/// Asks TypeSafe several yes/no questions (by id) about one `content` in one request: the
/// probability of yes for each, in the order asked.
pub type YesNos<'a> = &'a (dyn Fn(&str, &[(&str, &str)]) -> Result<Vec<f64>, String> + Sync);

/// The tools worth showing the writer for `goal`, asked of TypeSafe a batch at a time: the goal
/// once, one question per tool. The core built-ins always stay; the tools of a batch whose request
/// failed stay too, since leaving out one that was needed is worse. `done` hears how many have
/// been asked about, of how many, as batches come back.
pub fn pick(
    goal: &str,
    tools: Vec<ToolInfo>,
    yes_nos: YesNos,
    done: &(dyn Fn(usize, usize) + Sync),
) -> Vec<ToolInfo> {
    let questions: Vec<(usize, String)> = tools
        .iter()
        .enumerate()
        .filter(|(_, t)| !STEP_TOOLS.contains(&t.name.as_str()))
        .map(|(i, t)| {
            let what = t.description.lines().next().unwrap_or_default();
            let what = crate::runs::clip(what, ABOUT).0;
            (
                i,
                format!(
                    "Would a script that does the goal need to call the tool {}? The tool: {what}",
                    t.name
                ),
            )
        })
        .collect();
    let mut batches: Vec<Vec<(usize, String)>> = Vec::new();
    let mut size = 0;
    for q in questions {
        match batches.last_mut() {
            Some(b) if size + q.1.len() <= BATCH_CHARS => {
                size += q.1.len();
                b.push(q);
            }
            _ => {
                size = q.1.len();
                batches.push(vec![q]);
            }
        }
    }
    let state = format!("GOAL: {}", goal.trim());
    let total: usize = batches.iter().map(Vec::len).sum();
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let mut keep = vec![true; tools.len()];
    let answers: Vec<(Vec<usize>, Option<Vec<f64>>)> = std::thread::scope(|s| {
        let running: Vec<_> = batches
            .iter()
            .map(|batch| {
                let (state, asked) = (&state, &asked);
                s.spawn(move || {
                    let ids: Vec<String> = batch.iter().map(|(i, _)| format!("t{i}")).collect();
                    let qs: Vec<(&str, &str)> = ids
                        .iter()
                        .zip(batch)
                        .map(|(id, (_, q))| (id.as_str(), q.as_str()))
                        .collect();
                    let got = yes_nos(state, &qs).ok().filter(|p| p.len() == qs.len());
                    let n = asked.fetch_add(batch.len(), std::sync::atomic::Ordering::Relaxed);
                    done(n + batch.len(), total);
                    (batch.iter().map(|(i, _)| *i).collect(), got)
                })
            })
            .collect();
        running
            .into_iter()
            .map(|h| h.join().unwrap_or((Vec::new(), None)))
            .collect()
    });
    for (at, got) in answers {
        if let Some(ps) = got {
            for (i, p) in at.into_iter().zip(ps) {
                keep[i] = p >= KEEP;
            }
        }
    }
    tools
        .into_iter()
        .zip(keep)
        .filter_map(|(t, k)| k.then_some(t))
        .collect()
}

/// What the writer gave: the script and what it is called, says and takes.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Draft {
    pub name: String,
    pub summary: String,
    pub inputs: BTreeMap<String, Input>,
    pub code: String,
}

impl Draft {
    /// The type of `inputs` in its code, for the check.
    pub fn input_types(&self) -> Ty {
        let fields = self
            .inputs
            .iter()
            .map(|(k, i)| {
                let ty = match i.kind.as_str() {
                    "number" => Ty::Float,
                    "boolean" => Ty::Bool,
                    _ => Ty::Str,
                };
                (k.clone(), ty)
            })
            .collect();
        Ty::Obj(fields, true)
    }

    /// What is wrong with its inputs: every one needs a default, so the test can run.
    fn input_problems(&self) -> Vec<String> {
        self.inputs
            .iter()
            .filter(|(_, i)| i.default.is_none())
            .map(|(k, _)| format!("input {k:?} has no default; give every input one"))
            .collect()
    }
}

pub const SYSTEM: &str = r#"You write a script that an app saves and runs again later, in Rhai (not JavaScript, not Python). It runs on its own, with no person watching, using only the tools listed. Never write Python, bash or any other language: the app runs only Rhai.

Reply with exactly two code blocks and nothing else:
```json
{"name": "<short name, a few words>", "summary": "<what it does, one sentence>", "inputs": {"<name>": {"type": "string|number|boolean", "description": "<what it is>", "default": <value from the goal>}}}
```
```rhai
<the script>
```
Make values that someone may want to change on a later run (a site, a count, a folder, a topic) inputs, each with a default taken from the goal; read them as inputs.name. "inputs" may be {}.

How scripts work:
- Tools are functions that take one map: web_fetch(#{ url: "https://…" }). An MCP tool is mcp::server::tool(#{ .. }). tool("exact_name", #{ .. }) reaches one whose name has a dash.
- A tool's result is a value: shell gives #{ exit_code, stdout, stderr } and throws when the command fails; read_file, write_file, edit_file, web_fetch, browser and delegate give text.
- generate("instruction", data) has the model write text from data (summarise, translate, extract); data is kept apart from the instruction. decide("question", ["a", "b"], input) picks one option.
- run_flow("Name", #{ .. }) runs another workflow. The script's last value is its result: make it short and readable.
- Helpers: lines(), trimmed(), split(), parse_json(), to_json(), matches(pattern), quoted(value) for a value put into a shell command.
- Rhai: declare with let; strings in backticks interpolate ${x}; use .len() not .length; closures are |x| x + 1; for x in list { }; try { } catch (e) { }; no ?. or ||-defaults.
- Prefer web_fetch, read_file and MCP tools to shell; use shell only for what no other tool does.
- Call only the functions above, tools listed, and Rhai's own string, array and map methods. There is no regex extraction and no HTML parser: to pick items out of a page (headlines, prices, links), give the page to generate with an exact instruction ("List the 10 newest headlines on this page, one per line, nothing else") and work on its lines.
- Let generate do the reading: give it the whole page and ask for the finished answer in one go (for example "List the 10 newest articles on this page, each with its title, link and a one-sentence summary"). A team member reached with delegate can do the same. Parse in code only values a later call needs exactly, and skip empty ones before using them.
- If the goal asks for a Python, bash or other script, or for a file of code, ignore that part: do the work itself in Rhai with the tools, and never write code into a file.
- The result must hold what the goal asks for (the items themselves, not only a sentence about them), short and readable.
Write names of workflows, tools and team members out in quotes."#;

/// What the writer starts from.
#[derive(Clone, Copy)]
pub enum Start<'a> {
    /// Nothing: a new script.
    Scratch,
    /// A saved script, to change so it does the goal.
    Change(&'a Draft),
    /// Its last draft, and what was wrong with it.
    Fix(&'a Draft, &'a str),
}

fn blocks(draft: &Draft) -> String {
    let head = json!({"name": draft.name, "summary": draft.summary, "inputs": draft.inputs});
    format!(
        "```json\n{head}\n```\n```rhai\n{}\n```",
        draft.code.trim_end()
    )
}

/// The writer's message: the tools, the goal, and what it starts from.
pub fn message(goal: &str, tools: &[ToolInfo], start: Start) -> String {
    let mut m = String::from("TOOLS:\n");
    for t in tools.iter().take(script_ai::LISTED) {
        m.push_str(&script_ai::signature_line(t));
        m.push('\n');
    }
    m.push_str(&format!("\nGOAL: {}\n", goal.trim()));
    match start {
        Start::Scratch => {}
        Start::Change(draft) => m.push_str(&format!(
            "\nTHE SCRIPT NOW:\n{}\nChange it so it does the goal, keeping its name and what already works.\n",
            blocks(draft)
        )),
        Start::Fix(draft, wrong) => m.push_str(&format!(
            "\nYOUR LAST SCRIPT:\n{}\nWHAT WENT WRONG:\n{wrong}\nWrite it again, fixed.\n",
            blocks(draft)
        )),
    }
    m
}

/// The draft in a reply: its `json` block, if any, and its code.
pub fn read(reply: &str) -> Result<Draft, String> {
    let mut draft = Draft::default();
    let mut code = None;
    let mut rest = reply;
    while let Some((_, after)) = rest.split_once("```") {
        let (lang, body) = after.split_once('\n').unwrap_or((after, ""));
        let Some((block, next)) = body.split_once("```") else {
            code.get_or_insert(body);
            break;
        };
        match lang.trim() {
            "json" => {
                let head: Value = serde_json::from_str(block.trim())
                    .map_err(|e| format!("the json block is not JSON: {e}"))?;
                draft.name = text(&head, "name");
                draft.summary = text(&head, "summary");
                if let Some(inputs) = head.get("inputs").filter(|v| !v.is_null()) {
                    draft.inputs = serde_json::from_value(inputs.clone())
                        .map_err(|e| format!("the inputs are not right: {e}"))?;
                }
            }
            _ => {
                code.get_or_insert(block);
            }
        }
        rest = next;
    }
    let code = code.unwrap_or_default().trim_end();
    if code.trim().is_empty() {
        return Err("The reply had no rhai code block.".to_owned());
    }
    draft.code = format!("{code}\n");
    Ok(draft)
}

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Asks `model` for a script for `goal`, asking again while the check finds problems. The draft,
/// and what the check still finds wrong with it, if anything.
pub fn write(
    model: &dyn Fn(&str, &str) -> Result<String, String>,
    goal: &str,
    tools: &[ToolInfo],
    result: &dyn Fn(&str) -> Ty,
    start: Start,
) -> Result<(Draft, Vec<String>), String> {
    let mut asked = message(goal, tools, start);
    let mut best = None;
    for _ in 0..TRIES {
        let draft = match read(&model(SYSTEM, &asked)?) {
            Ok(d) => d,
            Err(why) => {
                asked = format!(
                    "{}\nYour reply could not be used: {why}\n",
                    message(goal, tools, start)
                );
                continue;
            }
        };
        let known = Known {
            tools,
            result,
            inputs: draft.input_types(),
            message: false,
        };
        let mut wrong: Vec<String> = draft.input_problems();
        wrong.extend(
            script_check::check(&draft.code, &known)
                .problems
                .iter()
                .map(Problem::to_string),
        );
        if wrong.is_empty() {
            return Ok((draft, wrong));
        }
        asked = message(goal, tools, Start::Fix(&draft, &wrong.join("\n")));
        best = Some((draft, wrong));
    }
    best.ok_or_else(|| "The model gave back no usable script.".to_owned())
}

/// The inputs a test run gets: each one's default.
pub fn defaults(draft: &Draft) -> Value {
    let map: Map<String, Value> = draft
        .inputs
        .iter()
        .filter_map(|(k, i)| Some((k.clone(), i.default.clone()?)))
        .collect();
    Value::Object(map)
}

/// What a test run did, for the judge and the writer: the goal, its result or failure, and each
/// call, the faked ones said to be, with up to `per_call` characters of each one's output.
pub fn report(goal: &str, o: &Outcome, per_call: usize) -> String {
    let clip = |s: &str| crate::runs::clip(s.trim(), per_call).0;
    let mut r = format!("GOAL: {}\n", goal.trim());
    match &o.ending {
        Ending::Succeeded => r.push_str(&format!(
            "RESULT:\n{}\n",
            crate::runs::clip(o.output.trim(), (per_call * 4).min(RESULT)).0
        )),
        Ending::Failed { step, error } => r.push_str(&format!("FAILED at {step}: {error}\n")),
        Ending::Waiting { step, .. } => r.push_str(&format!("STOPPED at {step}, which waits\n")),
        Ending::Stopped => r.push_str("STOPPED\n"),
    }
    r.push_str("CALLS:\n");
    for s in &o.steps {
        let said = match &s.error {
            Some(e) => format!("error: {}", clip(e)),
            None if s.output.contains(FAKED) => "faked in the test, not really made".to_owned(),
            None => clip(&s.output),
        };
        r.push_str(&format!("- {}: {} → {said}\n", s.id, s.what));
    }
    r
}

/// What TypeSafe is asked about a test run, each one judgment over [`judge_state`], by id.
pub const JUDGE_QUESTIONS: [(&str, &str); 3] = [
    (
        "gives",
        "Does `result` give the person what `goal` asks for?",
    ),
    (
        "real",
        "Does `result` hold real content from the source, such as titles, names or numbers?",
    ),
    ("error", "Is `result` an error message instead of content?"),
];

/// What the judge looks at, as named fields: the goal, the result and the calls, with what it
/// cannot see said.
pub fn judge_state(goal: &str, o: &Outcome) -> Value {
    let calls: Vec<String> = o
        .steps
        .iter()
        .map(|s| {
            let said = match &s.error {
                Some(e) => format!("error: {}", crate::runs::clip(e, 200).0),
                None if s.output.contains(FAKED) => "faked in the test, not really made".to_owned(),
                None => "done".to_owned(),
            };
            format!("{}: {} → {said}", s.id, crate::runs::clip(&s.what, 150).0)
        })
        .collect();
    json!({
        "goal": goal.trim(),
        "result": crate::runs::clip(o.output.trim(), RESULT * 2).0,
        "calls": calls,
        "note": "This is one test run of a script that will run again later. Parts of the goal about how it behaves when something goes wrong cannot be seen in one run. Calls that would change something were faked.",
    })
}

/// Whether TypeSafe's answers to [`JUDGE_QUESTIONS`] pass, the score to show, and what they said.
pub fn verdict(p: &[f64]) -> (bool, f64, String) {
    let at = |i: usize| p.get(i).copied().unwrap_or(0.0);
    let (gives, real, error) = (at(0), at(1), at(2));
    let pass = gives >= PASS && real >= 0.5 && error <= 0.3;
    let said = format!(
        "Judged: gives what the goal asks {gives:.2} (needs {PASS}), real content {real:.2} (needs 0.5), is an error {error:.2} (needs at most 0.3)."
    );
    (pass, gives, said)
}

/// The system prompt when a model, not TypeSafe, judges.
pub const JUDGE_SYSTEM: &str = "You check a test run of a script against its goal. Answer with one word: yes if it does what the goal asks, no if not. Calls faked in the test were not really made: judge whether they would be right.";

/// A model's yes or no, as a probability.
pub fn yes(reply: &str) -> f64 {
    let first = reply
        .trim()
        .trim_start_matches(|c: char| !c.is_alphabetic())
        .to_lowercase();
    if first.starts_with("yes") { 1.0 } else { 0.0 }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::workflow::engine::StepLog;
    use std::cell::RefCell;

    fn tool(name: &str) -> ToolInfo {
        ToolInfo {
            name: name.into(),
            description: format!("does {name}"),
            schema: json!({"properties": {"url": {"type": "string"}}, "required": ["url"]}),
        }
    }

    #[test]
    fn tools_are_picked_in_batches_with_the_goal_once_keeping_core_ones_and_failed_batches() {
        let mut tools = vec![
            tool("web_fetch"),
            tool("mcp__gmail__send"),
            tool("mcp__news__latest"),
        ];
        tools.extend((0..400).map(|i| ToolInfo {
            description: "Does one long described thing. ".repeat(8),
            ..tool(&format!("mcp__big__t{i}"))
        }));
        tools[3].description = "x".repeat(10_000);
        let calls = std::sync::Mutex::new(Vec::new());
        let yes_nos = |state: &str, qs: &[(&str, &str)]| -> Result<Vec<f64>, String> {
            assert_eq!(state, "GOAL: latest news");
            assert!(
                qs.iter().all(|(_, q)| !q.contains("web_fetch")),
                "core tools are not asked about"
            );
            assert!(
                qs.iter().all(|(_, q)| q.len() < 500),
                "descriptions are cut"
            );
            calls.lock().unwrap().push(qs.len());
            if qs.iter().any(|(_, q)| q.contains("mcp__big__t399")) {
                return Err("down".into());
            }
            Ok(qs
                .iter()
                .map(|(_, q)| if q.contains("mcp__news") { 0.9 } else { 0.1 })
                .collect())
        };
        let progress = std::sync::Mutex::new(Vec::new());
        let done = |n: usize, of: usize| progress.lock().unwrap().push((n, of));
        let kept: Vec<String> = pick("latest news", tools, &yes_nos, &done)
            .into_iter()
            .map(|t| t.name)
            .collect();
        let calls = calls.into_inner().unwrap();
        assert!(calls.len() >= 2 && calls.len() < 10, "{calls:?}");
        assert_eq!(calls.iter().sum::<usize>(), 402);
        assert!(
            kept.starts_with(&["web_fetch".to_owned(), "mcp__news__latest".to_owned()]),
            "{kept:?}"
        );
        assert!(!kept.contains(&"mcp__gmail__send".to_owned()));
        assert!(
            kept.contains(&"mcp__big__t399".to_owned()),
            "a failed batch keeps its tools"
        );
        assert_eq!(
            progress.into_inner().unwrap().iter().map(|p| p.0).max(),
            Some(402)
        );
    }

    #[test]
    fn a_reply_gives_its_head_and_code_in_either_order() {
        let d = read("Here:\n```rhai\nlet n = inputs.count;\nn\n```\n```json\n{\"name\": \"Count\", \"summary\": \"Counts\", \"inputs\": {\"count\": {\"type\": \"number\", \"default\": 5}}}\n```").unwrap();
        assert_eq!((d.name.as_str(), d.summary.as_str()), ("Count", "Counts"));
        assert_eq!(d.code, "let n = inputs.count;\nn\n");
        assert_eq!(defaults(&d), json!({"count": 5}));
        assert!(read("```json\n{}\n```").is_err());
        assert!(read("```json\nnot json\n```\n```rhai\n1\n```").is_err());
    }

    #[test]
    fn the_writer_is_asked_again_with_what_the_check_found() {
        let tools = vec![tool("web_fetch")];
        let replies = [
            "```json\n{\"name\": \"N\", \"inputs\": {\"site\": {\"type\": \"string\"}}}\n```\n```rhai\nweb_fetch(#{ link: inputs.site })\n```",
            "```json\n{\"name\": \"N\", \"inputs\": {\"site\": {\"type\": \"string\", \"default\": \"https://a.b\"}}}\n```\n```rhai\nweb_fetch(#{ url: inputs.site })\n```",
        ];
        let asked = RefCell::new(Vec::new());
        let model = |system: &str, m: &str| {
            assert!(system.contains("Never write Python"));
            asked.borrow_mut().push(m.to_owned());
            Ok(replies[asked.borrow().len() - 1].to_owned())
        };
        let result = |_: &str| Ty::Str;
        let (d, wrong) = write(&model, "fetch a site", &tools, &result, Start::Scratch).unwrap();
        assert!(wrong.is_empty(), "{wrong:?}");
        assert_eq!(d.code, "web_fetch(#{ url: inputs.site })\n");
        let second = &asked.borrow()[1];
        assert!(
            second.contains("has no default") && second.contains("link"),
            "{second}"
        );
    }

    #[test]
    fn the_report_shows_the_result_and_says_which_calls_were_faked() {
        let step = |id: &str, output: &str| StepLog {
            id: id.into(),
            kind: "tool".into(),
            what: format!("call {id}"),
            output: output.into(),
            error: None,
            ms: 0,
            path: String::new(),
            rounds: Vec::new(),
            running: false,
            pinned: false,
        };
        let o = Outcome {
            output: "3 stories".into(),
            steps: vec![step("line 1", "<html>"), step("line 2", FAKED)],
            ..crate::workflow::script::empty()
        };
        let r = report("news", &o, FOR_JUDGE);
        assert!(r.contains("RESULT:\n3 stories"), "{r}");
        assert!(r.contains("line 2: call line 2 → faked in the test"), "{r}");
        assert_eq!((yes("Yes."), yes("no"), yes("**yes**")), (1.0, 0.0, 1.0));
        let state = judge_state("news", &o);
        assert_eq!(state["result"], "3 stories");
        assert_eq!(
            state["calls"][1],
            "line 2: call line 2 → faked in the test, not really made"
        );
        assert!(verdict(&[0.8, 0.9, 0.1]).0);
        assert!(!verdict(&[0.8, 0.9, 0.6]).0, "an error message fails");
        assert!(!verdict(&[0.6, 0.9, 0.1]).0);
        assert!(
            verdict(&[0.6, 0.9, 0.1])
                .2
                .contains("gives what the goal asks 0.60")
        );
    }
}
