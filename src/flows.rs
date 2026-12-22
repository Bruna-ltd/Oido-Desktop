//! Workflows in the app: learning one from a chat (a draft you confirm or change), saving it, and
//! running it, either from the Workflows page or when an agent calls `run_workflow`. The steps and
//! the engine are in [`crate::workflow`]; this is where they meet the model, the tools and the
//! screens.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::{Map, Value, json};

use crate::app::{App, Route, now};
use crate::command::{self, Finish};
use crate::completion::{self, Completion, Endpoint, Request, Turn};
use crate::credentials::Credential;
use crate::model::{Message, new_id};
use crate::models::ModelRef;
use crate::providers::ModelStatus;
use crate::store::Counted;
use crate::usage::{Source, Totals};
use crate::workflow::compile::{self, Trace};
use crate::workflow::definition::{Definition, is_step_tool};
use crate::workflow::engine::{self, Ending, Env, Outcome, ToolOutcome, Usage};
use crate::workflow::pause::{Decision, Snapshot};
use crate::workflow::{Draft, Pause, Published, RunRecord, RunStatus, Saved};

/// What is happening to a chat's draft, when something is.
#[derive(Clone, PartialEq, Debug)]
pub enum Teach {
    Working(&'static str),
    Failed(String),
}

/// The request that led to the work in a chat, and the tool calls that did it, since the last
/// divider. Calls still waiting for a result, and the workflow tools themselves, are left out.
/// What a server answered with: an object or a list when it is JSON, so a later step can use
/// its fields; else the words.
pub(crate) fn structured(text: &str) -> Value {
    match serde_json::from_str::<Value>(text.trim()) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => v,
        _ => Value::String(text.to_owned()),
    }
}

pub fn trace_of(messages: &[Message]) -> (String, Vec<Trace>) {
    let start = messages
        .iter()
        .rposition(|m| matches!(m, Message::Divider(_)))
        .map_or(0, |i| i + 1);
    let mut request = Vec::new();
    let mut trace = Vec::new();
    for m in &messages[start..] {
        match m {
            Message::User(p) => request.push(p.text.as_str()),
            Message::Assistant { tools, .. } => {
                for t in tools {
                    let useful = is_step_tool(&t.name) || t.name == crate::tools::ASK;
                    if let (true, Some(result), false) = (useful, &t.output, t.id.is_empty()) {
                        trace.push(Trace {
                            tool: t.name.clone(),
                            args: t.args.clone(),
                            result: result.clone(),
                        });
                    }
                }
            }
            Message::Divider(_) | Message::Summary { .. } => {}
        }
    }
    (request.join("\n\n"), trace)
}

/// What an agent with saved workflows is told, above the list of them. Last in its instructions,
/// so it outranks the advice to write a script for a list of items.
const WORKFLOWS_RULE: &str = "Your saved workflows are listed below. Check them first, before any other way of working, including writing a script or calling tools yourself: when the request matches what one of them does, even loosely or with a misspelt name, call `run_workflow` with its exact name straight away, without asking first, and answer from its result. Ask only if an input it needs is missing and cannot be worked out from the request. If none fits, carry on as usual.";

/// See [`Prep::dry`].
pub(crate) type Dry = Arc<dyn Fn(&str, &Value) -> Option<Value> + Send + Sync>;

/// What a model call or a run needs, worked out before leaving the UI thread.
#[derive(Clone)]
pub(crate) struct Prep {
    /// A dry run's question before a call that changes something: `None` makes the call, a value
    /// skips it and is given back instead.
    pub dry: Option<Dry>,
    pub endpoint: Endpoint,
    pub credential: Option<Credential>,
    pub model: String,
    pub provider: String,
    /// The provider's name, for saying who failed.
    pub who: String,
    /// The agent's working folder, where file tools work.
    pub workdir: Option<PathBuf>,
    /// Where commands run: that folder, or home.
    pub shell_dir: PathBuf,
    /// The guardrails on when it started.
    pub guard: crate::guard::Guard,
    /// Who a call a rule questions is put to, since nobody watches the work.
    pub asker: crate::guard::ask::Asker,
    /// Whether the agent's working folder counts as the person's own, so what is read from it is
    /// not outside text.
    pub trust_folder: bool,
    /// The places its agent has blocked for itself, beside the guard's.
    pub blocked: Vec<crate::guard::Blocked>,
    /// The tools each call to which waits for a go-ahead: a team member's own (see
    /// [`crate::guard::approvals`]); none for a workflow's steps, since the run waited once before
    /// it started.
    pub ask: Vec<String>,
    /// The MCP tools the workflow calls, each with how to reach its server.
    pub mcp: Vec<McpTool>,
    /// The channels its steps send on (see [`crate::channels::tools::Reach`]).
    pub channels: Vec<crate::channels::tools::Reach>,
    /// The workflows its `flow` steps run, those they run too, and so on.
    pub flows: Vec<Saved>,
    /// The team members its `delegate` steps hand tasks to.
    pub crew: Vec<crate::delegate::Crew>,
    /// Outside text whoever wrote the steps had in view: a model wrote them, so what they do is
    /// held for it, as a call of that model's would be.
    pub outside: Option<String>,
    /// Who answers System One steps (TypeSafe, your own server), with their keys, when a step
    /// asks one.
    pub typesafe: crate::typesafe::Backends,
    /// The browser connector, when the workflow drives the browser.
    pub browser: Option<crate::connector::Connector>,
    /// The hooks that look at its tool calls.
    pub hooks: crate::hooks::Worker,
}

/// An MCP tool a workflow step calls.
#[derive(Clone)]
pub(crate) struct McpTool {
    /// The name a step uses: `mcp__server__tool`.
    pub name: String,
    /// The name the server knows it by.
    pub tool: String,
    pub target: crate::mcp::client::Target,
    /// The Google sign-in, for a built-in extension: it is called through its own code, not
    /// reached as a server.
    pub account: Option<crate::extensions::google::Account>,
}

/// What a run gave back: how it went, and the sign-in tokens MCP servers renewed on the way, to be
/// saved.
type Ran = (
    Outcome,
    Vec<(String, crate::mcp::oauth::Tokens)>,
    Vec<crate::delegate::Taken>,
);

/// The most a script gives back, in bytes: what it reads stays out of the chat, and so does what
/// it makes too much of.
const SCRIPT_RESULT: usize = 8_000;

pub(crate) fn script_spec() -> crate::completion::ToolSpec {
    crate::completion::ToolSpec {
        name: crate::tools::SCRIPT.into(),
        description: "Run steps on your own and get back only what the last one gives. Use it instead of calling tools one by one whenever you would fetch, read or list many things and then filter or judge them: what the steps read never enters your context. `steps` is a list of {\"id\", \"kind\", \"bind\"?, ...}. Kinds: `tool` {tool, args} calls a tool by name (shell, web_fetch, read_file, write_file, edit_file, get_date, get_time, delegate, an mcp__ tool, or while TypeSafe is connected typesafe_yes_no {content, question}, a quick yes/no with `yes_probability`); `code` {script} runs a Rhai script, its last value is the result; `generate` {instruction, reply?: [{name, kind: text|number|yes_no|list|choice, options? (for choice), optional?}]} asks the model one narrow thing; `decide` {question, options, input?}; `for_each` {over, as?, collect?, steps} (`collect` is an expression over the round's values for what each round gives instead of its last step's value); `parallel` {branches: [{name, steps}]}; `if` {cond, then, else}; `set` {values}; `try` {steps, retries?, catch?}. `bind` names a step's result (it is the step's `id` when you leave it out); later steps read it as {{name}} or {{name.field}} in text (`args` values such as \"id\": \"{{msg.id}}\", and `instruction`), and as plain `name` or `name.field` in Rhai fields (`over`, `cond`, `script`). Rhai is not JavaScript: declare with `let`, use `.len()` not `.length`, `.push(x)`, closures `|h| h.name == \"Subject\"` not `=>`, `if x != () {}` not `?.` or `||` defaults, and `for item in list { ... }`. In `for_each`, `item` is the current one. For a big list: `tool` to fetch, `code` to drop what plainly does not matter, `for_each` with a yes_no `generate` for what needs judgment, `code` to collect. End with a `code` step that returns a short result: the last step's value is all you get, cut at 8,000 characters. It cannot ask the person; a step a rule questions waits for them as usual. Instead of `steps` you may send `code`: the same work as one Rhai script, where tools are functions taking a map (`let found = mcp::gmail::search(#{ query: \"is:unread\" });`, `shell(#{ command: \"ls\" })`), `generate(\"instruction\", data)` (or `generate(\"instruction\", data, #{ score: \"number\", level: [\"low\", \"high\"], why: \"text?\" })` for a checked map of fields; `delegate(#{ agent, task, reply: #{..} })` the same) and `decide(\"question\", [\"a\", \"b\"], input)` reach the model, `tool(\"exact_name\", #{..})` a tool whose name has a dash, and the last value is the result. It cannot use `ask`. It saves nothing: for a script the person can run again, use make_script.".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "steps": {"type": "array", "items": {"type": "object"}, "description": "The steps, run in order."},
                "code": {"type": "string", "description": "Or the work as one Rhai script, instead of steps."}
            }
        }),
    }
}

/// A line saying what a script is, for lists: its steps.
pub(crate) fn script_summary(args: &str) -> String {
    let v: Value = serde_json::from_str(args).unwrap_or(Value::Null);
    if let Some(code) = v.get("code").and_then(Value::as_str) {
        return format!("{} lines of code", code.lines().count());
    }
    let steps = v.get("steps").and_then(Value::as_array);
    match steps {
        Some(steps) => format!("{} steps", steps.len()),
        None => args.to_owned(),
    }
}

/// The steps of a script call as a definition, or why they cannot run. A script runs at once and
/// on its own, so nothing in it may pause or hand on to a saved workflow.
fn parse_script(args: &str) -> Result<Definition, String> {
    let v: Value =
        serde_json::from_str(args).map_err(|_| "the arguments were not JSON.".to_owned())?;
    if let Some(code) = v
        .get("code")
        .and_then(Value::as_str)
        .filter(|c| !c.trim().is_empty())
    {
        if crate::workflow::script::calls_ask(code) {
            return Err(
                "a script cannot use ask: it runs at once, with nobody to answer.".to_owned(),
            );
        }
        let def = Definition {
            script: code.to_owned(),
            ..Definition::default()
        };
        crate::workflow::definition::validate(&def).map_err(|bad| bad.join(" "))?;
        return Ok(def);
    }
    // Some models send the list as text holding JSON; it is read as the list it holds.
    let mut steps = match v.get("steps") {
        Some(Value::String(text)) => serde_json::from_str(text).map_err(|e| bad_json(text, &e))?,
        Some(list) => list.clone(),
        None => return Err("give `steps`, a list of steps.".to_owned()),
    };
    if let Some(inner) = steps.get("steps").filter(|_| steps.is_object()) {
        steps = inner.clone();
    }
    if !steps.is_array() {
        return Err("`steps` must be a JSON array of step objects.".to_owned());
    }
    name_results(&mut steps);
    let mut known = std::collections::BTreeSet::from(["item".to_owned()]);
    known_names(&steps, &mut known);
    forgive(&mut steps, &known);
    let def: Definition = serde_json::from_value(json!({ "steps": steps }))
        .map_err(|e| format!("the steps are not valid: {e}"))?;
    if def.steps.is_empty() {
        return Err("`steps` is empty.".to_owned());
    }
    let mut refused = None;
    crate::workflow::definition::each_step(&def.steps, &mut |s| {
        if s.kind == crate::workflow::definition::WAIT
            || s.kind == crate::workflow::definition::FLOW
        {
            refused.get_or_insert(s.kind.clone());
        }
    });
    if let Some(kind) = refused {
        return Err(format!("a script cannot use a {kind} step."));
    }
    crate::workflow::definition::validate(&def).map_err(|bad| bad.join(" "))?;
    Ok(def)
}

/// Why text sent as `steps` is not JSON, with where: a model that is only told "not a list" sends
/// the same text again.
fn bad_json(text: &str, e: &serde_json::Error) -> String {
    let at = text
        .lines()
        .take(e.line().saturating_sub(1))
        .map(|l| l.len() + 1)
        .sum::<usize>()
        + e.column().saturating_sub(1);
    let start = text.floor_char_boundary(at.saturating_sub(60));
    let end = text.ceil_char_boundary((at + 20).min(text.len()));
    format!(
        "`steps` is not valid JSON: {e}, here: …{}… Check that every {{ and [ is closed; send `steps` as an array, not as text.",
        &text[start..end]
    )
}

/// Gives each step that has a result and no `bind` its `id` as the name, so a script that forgets
/// `bind` still finds its results. Walks the steps inside steps, and not the arguments.
fn name_results(v: &mut Value) {
    match v {
        Value::Array(list) => list.iter_mut().for_each(name_results),
        Value::Object(step) => {
            let valued = [
                "tool", "generate", "decide", "code", "for_each", "parallel", "http",
            ];
            let named = step.get("id").and_then(Value::as_str).filter(|id| {
                id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !id.starts_with(|c: char| c.is_ascii_digit())
            });
            let kind = step.get("kind").and_then(Value::as_str);
            if let (Some(id), Some(kind)) = (named, kind)
                && valued.contains(&kind)
                && !step.contains_key("bind")
            {
                let id = id.to_owned();
                step.insert("bind".into(), Value::String(id));
            }
            for (key, inner) in step.iter_mut() {
                if !matches!(key.as_str(), "args" | "values") {
                    name_results(inner);
                }
            }
        }
        _ => {}
    }
}

/// The names steps give their results, and the names `for_each` gives its items.
fn known_names(v: &Value, out: &mut std::collections::BTreeSet<String>) {
    match v {
        Value::Array(list) => list.iter().for_each(|s| known_names(s, out)),
        Value::Object(step) => {
            for key in ["bind", "as"] {
                out.extend(step.get(key).and_then(Value::as_str).map(str::to_owned));
            }
            for (key, inner) in step {
                if !matches!(key.as_str(), "args" | "values") {
                    known_names(inner, out);
                }
            }
        }
        _ => {}
    }
}

/// Mends the two ways a script mixes up where `{{ }}` goes, which models do both ways: braces
/// around a Rhai field (`over`, `cond`, `on`) are taken off, and a text value in `args` that is
/// only the name of a result or item (`"msg.id"`) is put in braces, as it was meant.
fn forgive(v: &mut Value, known: &std::collections::BTreeSet<String>) {
    match v {
        Value::Array(list) => {
            show_what_was_read(list);
            list.iter_mut().for_each(|s| forgive(s, known));
        }
        Value::Object(step) => {
            for key in ["over", "cond", "on"] {
                if let Some(Value::String(text)) = step.get_mut(key)
                    && let Some(inner) = text
                        .trim()
                        .strip_prefix("{{")
                        .and_then(|t| t.strip_suffix("}}"))
                {
                    *text = inner.trim_start_matches('=').trim().to_owned();
                }
            }
            if let Some(args) = step.get_mut("args") {
                wrap_names(args, known);
            }
            for (key, inner) in step.iter_mut() {
                if !matches!(key.as_str(), "args" | "values") {
                    forgive(inner, known);
                }
            }
        }
        _ => {}
    }
}

/// A `generate` that names nothing in its instruction sees nothing: it is asked about an email or
/// a page it was never shown, and says no to all. It is given the step before it, which is what
/// was just read.
fn show_what_was_read(steps: &mut [Value]) {
    let mut read: Option<String> = None;
    for step in steps {
        let Some(map) = step.as_object_mut() else {
            continue;
        };
        let kind = map
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if kind == "generate"
            && let Some(name) = &read
            && let Some(Value::String(text)) = map.get_mut("instruction")
            && !text.contains("{{")
        {
            text.push_str(&format!("\n\n{{{{{name}}}}}"));
        }
        if matches!(kind.as_str(), "tool" | "code" | "http")
            && let Some(bind) = map.get("bind").and_then(Value::as_str)
        {
            read = Some(bind.to_owned());
        }
    }
}

fn wrap_names(v: &mut Value, known: &std::collections::BTreeSet<String>) {
    match v {
        Value::String(text) => {
            let path = text.split('.').all(|part| {
                !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            if path && known.contains(text.split('.').next().unwrap_or_default()) {
                *text = format!("{{{{{text}}}}}");
            }
        }
        Value::Array(list) => list.iter_mut().for_each(|s| wrap_names(s, known)),
        Value::Object(map) => map.values_mut().for_each(|s| wrap_names(s, known)),
        _ => {}
    }
}

/// What a script's run says to the agent: its result, cut to size, or why it failed.
fn script_finish(o: &Outcome) -> Finish {
    match &o.ending {
        Ending::Succeeded => {
            let (shown, cut) = crate::runs::clip(o.output.trim(), SCRIPT_RESULT);
            Finish::Done(match (shown.is_empty(), cut) {
                (true, _) => "The script ran and gave no result.".to_owned(),
                (false, false) => shown,
                (false, true) => format!(
                    "{shown}\n[cut: the result was {} bytes; make the last step return less]",
                    o.output.trim().len()
                ),
            })
        }
        Ending::Failed { step, error } => {
            Finish::Done(format!("The script failed at step {step}: {error}"))
        }
        Ending::Waiting { step, .. } => {
            Finish::Done(format!("The script stopped at step {step}, which waits."))
        }
        Ending::Stopped => Finish::Stopped("The person stopped the script.".to_owned()),
    }
}

pub(crate) fn ask(
    p: &Prep,
    cancel: &AtomicBool,
    system: &str,
    message: &str,
) -> Result<Completion, String> {
    let request = Request {
        model: p.model.clone(),
        system: Some(system.to_owned()),
        context: None,
        turns: vec![Turn::user(message)],
        think: None,
        tools: Vec::new(),
        cache_key: None,
    };
    let mut hidden = crate::guard::Hidden::default();
    let request = p.guard.request(request, &mut hidden);
    completion::complete(&p.endpoint, p.credential.as_ref(), &request, cancel)
        .map(|mut c| {
            // The step's output stays on this computer, so it carries the real values.
            c.text = hidden.reveal(&c.text);
            c
        })
        .map_err(|e| e.describe(&p.who))
}

/// Runs the workflow's steps with real tools and a real model. Blocks.
/// Told the log of a run each time a step begins or ends, from the worker's thread.
pub(crate) type Watch = Arc<dyn Fn(Vec<crate::workflow::engine::StepLog>) + Send + Sync>;

/// How a run begins: from the top with its inputs, or from where a paused one stopped.
pub(crate) enum Go {
    Fresh(Value),
    /// Fresh, started by a message, which it reads as `message`.
    Started(Value, engine::Started),
    Resume(Snapshot, Decision),
    /// The editor's test run: the whole workflow, or up to and including top-level step `last`
    /// taking the first steps from their memos, with the draft's pins. Only the editor makes one.
    Test {
        inputs: Value,
        started: Option<engine::Started>,
        through: Option<(usize, Vec<engine::Memo>)>,
        pins: engine::Pins,
    },
}

fn work(def: &Definition, go: Go, p: &Prep, stop: &Arc<AtomicBool>, watch: Option<&Watch>) -> Ran {
    let renewed = std::sync::Mutex::new(Vec::new());
    let handed = std::sync::Mutex::new(Vec::new());
    // What the browser remembers of pages it read (their refs) is this run's alone.
    let tabs = format!("workflow-{}", crate::model::new_id());
    let cancel: &AtomicBool = stop;
    let place = crate::guard::Place {
        root: p.shell_dir.clone(),
        home: dirs::home_dir(),
        blocked: p.blocked.clone(),
        ask: Vec::new(),
    };
    let run_tool = |name: &str, args: &Value, outside: Option<&str>| -> ToolOutcome {
        // A step is one you saved, not one a model chose, so outside text does not hold it, unless
        // a model wrote the steps with outside text in view.
        let outside = outside.or(p.outside.as_deref());
        let (_, found) = p.guard.review(
            &crate::guard::Hidden::default(),
            name,
            &args.to_string(),
            &place,
            outside,
        );
        if let Some(f) = found {
            let (_, refused) =
                crate::guard::unattended(&p.asker, name, &args.to_string(), None, &f, stop);
            if let Some(told) = refused {
                return ToolOutcome {
                    value: Value::Null,
                    error: Some(told),
                    ..ToolOutcome::default()
                };
            }
        }
        // The hooks look at a step's call once the rules let it through; what they change is looked
        // at by the rules again. Their notes have no run to go in.
        let original = args.to_string();
        let mut text_args = original.clone();
        let mut noted = Vec::new();
        if let Some(told) = p.hooks.before(
            &p.asker,
            (&p.guard, &place, outside),
            name,
            &mut text_args,
            stop,
            &mut noted,
        ) {
            return ToolOutcome {
                value: Value::Null,
                error: Some(told),
                ..ToolOutcome::default()
            };
        }
        let changed: Value;
        let args = if text_args == original {
            args
        } else {
            changed = serde_json::from_str(&text_args).unwrap_or(Value::Null);
            &changed
        };
        let mut done = (|| -> ToolOutcome {
            if name == crate::tools::DELEGATE {
                let (who, task) = crate::delegate::parse(&args.to_string());
                let Some(member) = p.crew.iter().find(|c| c.is(&who)) else {
                    return ToolOutcome {
                        error: Some(format!(
                            "{who:?} is not an agent this workflow can hand to."
                        )),
                        ..ToolOutcome::default()
                    };
                };
                if crate::delegate::in_background(&args.to_string()) {
                    member.start(&task, outside);
                    return ToolOutcome {
                        value: Value::String(format!(
                            "Handed to {who}, not waiting for its answer."
                        )),
                        ..ToolOutcome::default()
                    };
                }
                let taken = member.take(&task, outside, stop);
                let done = match taken.answer() {
                    Ok(text) => ToolOutcome {
                        value: Value::String(text),
                        outside: taken
                            .outside()
                            .then_some("a team member's answer, written with outside text in view"),
                        ..ToolOutcome::default()
                    },
                    Err(why) => ToolOutcome {
                        error: Some(why),
                        ..ToolOutcome::default()
                    },
                };
                if let Ok(mut all) = handed.lock() {
                    all.push(taken);
                }
                return done;
            }
            if let Some((reach, tool)) = crate::channels::tools::reach_for(&p.channels, name) {
                return match reach.call(tool, args, &p.shell_dir) {
                    Ok(said) => ToolOutcome {
                        value: Value::String(said),
                        ..ToolOutcome::default()
                    },
                    Err(why) => ToolOutcome {
                        error: Some(why),
                        ..ToolOutcome::default()
                    },
                };
            }
            if let Some(m) = p.mcp.iter().find(|m| m.name == name) {
                // An extension's tool with fields answers with them; a server's answer that is JSON
                // is read as JSON, so later steps can use its fields.
                let done = match (&m.account, crate::extensions::find(&m.target.id)) {
                    (Some(account), Some(ext)) => crate::extensions::google::call_value(
                        ext,
                        &m.tool,
                        args,
                        account.clone(),
                        cancel,
                    ),
                    _ => {
                        let done = crate::mcp::client::call_tool(
                            m.target.clone(),
                            &m.tool,
                            args.clone(),
                            cancel,
                        );
                        crate::mcp::client::Outcome {
                            result: done.result.map(|text| structured(&text)),
                            tokens: done.tokens,
                        }
                    }
                };
                if let (Some(tokens), Ok(mut kept)) = (done.tokens, renewed.lock()) {
                    kept.push((m.target.id.clone(), tokens));
                }
                return match done.result {
                    Ok(value) => ToolOutcome {
                        value,
                        ..ToolOutcome::default()
                    },
                    Err(why) => ToolOutcome {
                        error: Some(why),
                        ..ToolOutcome::default()
                    },
                };
            }
            if crate::typesafe::is_tool(name) {
                let Some(to) = p.typesafe.for_tool(name) else {
                    return ToolOutcome {
                        error: Some(format!("{}.", crate::typesafe::Answerers::why_not(name))),
                        ..ToolOutcome::default()
                    };
                };
                let text = crate::typesafe::run(to, p.workdir.as_deref(), name, &args.to_string());
                if text.starts_with("Error:") {
                    return ToolOutcome {
                        error: Some(text),
                        ..ToolOutcome::default()
                    };
                }
                // The answer is JSON, so later steps read its fields (`yes_probability`, …).
                return ToolOutcome {
                    value: serde_json::from_str(&text).unwrap_or(Value::String(text)),
                    ..ToolOutcome::default()
                };
            }
            if name == crate::connector::NAME {
                let Some(browser) = &p.browser else {
                    return ToolOutcome {
                        error: Some("The browser was not made ready for this run.".to_owned()),
                        ..ToolOutcome::default()
                    };
                };
                let text = browser.run(&tabs, &args.to_string());
                let error = text.starts_with("Error:").then(|| text.clone());
                return ToolOutcome {
                    value: Value::String(text),
                    error,
                    ..ToolOutcome::default()
                };
            }
            if crate::workflow::clock::is(name) {
                return ToolOutcome {
                    value: crate::workflow::clock::run(name),
                    ..ToolOutcome::default()
                };
            }
            if name == crate::tools::SHELL {
                let Some(spec) = command::parse(&args.to_string()) else {
                    return ToolOutcome {
                        value: Value::Null,
                        error: Some("No command was given.".to_owned()),
                        ..ToolOutcome::default()
                    };
                };
                let raw = command::run_raw(&spec, &p.shell_dir, cancel);
                return ToolOutcome {
                    value: json!({
                        "exit_code": match raw.end { command::Ended::Exit(Some(c)) => json!(c), _ => Value::Null },
                        "stdout": raw.stdout,
                        "stderr": raw.stderr,
                    }),
                    error: (!raw.succeeded()).then(|| raw.text()),
                    ..ToolOutcome::default()
                };
            }
            if name == crate::web::NAME {
                let text = crate::web::fetch(&args.to_string());
                let error = text.starts_with("Error:").then(|| text.clone());
                return ToolOutcome {
                    value: Value::String(text),
                    error,
                    ..ToolOutcome::default()
                };
            }
            let Some(root) = &p.workdir else {
                return ToolOutcome {
                    value: Value::Null,
                    error: Some("This agent has no working folder for files.".to_owned()),
                    ..ToolOutcome::default()
                };
            };
            let text = crate::files::run(root, name, &args.to_string());
            let error = text.starts_with("Error:").then(|| text.clone());
            ToolOutcome {
                value: Value::String(text),
                error,
                ..ToolOutcome::default()
            }
        })();
        let shown = done.error.clone().unwrap_or_else(|| match &done.value {
            Value::String(s) => s.clone(),
            v => v.to_string(),
        });
        let hooked = p.hooks.after(name, &text_args, shown.clone(), &mut noted);
        if hooked != shown {
            if done.error.is_some() {
                done.error = Some(hooked);
            } else {
                done.value = Value::String(hooked);
            }
        }
        done
    };
    // Where a result came from decides whether what is made of it is held, whatever the tool.
    let tool = |name: &str, args: &Value, outside: Option<&str>| -> ToolOutcome {
        if let Some(dry) = &p.dry
            && !crate::flow_editor::reads_only(name)
            && let Some(made_up) = dry(name, args)
        {
            return ToolOutcome {
                value: made_up,
                ..ToolOutcome::default()
            };
        }
        let mut done = run_tool(name, args, outside);
        done.outside = done
            .outside
            .or_else(|| crate::guard::taint::result_source(name, p.trust_folder));
        done
    };
    let model = |system: &str, message: &str| -> Result<(String, Usage), String> {
        ask(p, cancel, system, message).map(|c| {
            (
                c.text,
                Usage {
                    calls: 1,
                    input: c.tokens.input.unwrap_or(0),
                    output: c.tokens.output.unwrap_or(0),
                    cache_read: c.tokens.cache_read.unwrap_or(0),
                    cache_write: c.tokens.cache_write.unwrap_or(0),
                },
            )
        })
    };
    let progress = |steps: &[crate::workflow::engine::StepLog]| {
        if let Some(watch) = watch {
            watch(steps.to_vec());
        }
    };
    let env = Env {
        tool: &tool,
        model: &model,
        cancel: stop,
        flow: &|name: &str| {
            p.flows
                .iter()
                .find(|w| w.name.eq_ignore_ascii_case(name))
                .map(|w| (w.id.clone(), w.definition.clone()))
        },
        progress: watch.is_some().then_some(&progress),
    };
    let outcome = match go {
        Go::Fresh(inputs) => engine::execute(def, &inputs, &env),
        Go::Started(inputs, m) => engine::execute_with(def, &inputs, Some(&m), &env),
        Go::Resume(snapshot, decision) => engine::resume(def, snapshot, decision, &env),
        Go::Test {
            inputs,
            started,
            through,
            pins,
        } => engine::execute_test(
            def,
            &inputs,
            started.as_ref(),
            through
                .as_ref()
                .map(|(last, done)| (*last, done.as_slice())),
            pins,
            &env,
        ),
    };
    if let Some(browser) = &p.browser {
        browser.forget(&tabs);
    }
    (
        outcome,
        renewed.into_inner().unwrap_or_default(),
        handed.into_inner().unwrap_or_default(),
    )
}

impl App {
    // ---- loading

    /// Reads the saved workflows and drafts from the database.
    pub(crate) fn load_workflows(&mut self) {
        let Some(db) = &self.store else {
            return;
        };
        match db.list_workflows() {
            Ok(list) => self.workflows = list,
            Err(e) => eprintln!("oido: could not read workflows: {e}"),
        }
        match db.list_drafts() {
            Ok(list) => {
                self.drafts = list
                    .into_iter()
                    .map(|d| (d.session_id.clone(), d))
                    .collect();
            }
            Err(e) => eprintln!("oido: could not read workflow drafts: {e}"),
        }
    }

    // ---- what a model call or a run needs

    pub(crate) fn prepare_model(&self, agent_id: &str) -> Result<Prep, String> {
        self.prepare_model_with(agent_id, None)
    }

    /// The same, on `chosen` when there is one, not the agent's own model.
    pub(crate) fn prepare_model_with(
        &self,
        agent_id: &str,
        chosen: Option<&crate::models::ModelRef>,
    ) -> Result<Prep, String> {
        let agent = self
            .roster
            .agent_ref(agent_id)
            .ok_or("That agent is gone.")?;
        self.prepare_model_for(agent, chosen)
    }

    /// The same for an agent that need not be in the roster, such as a lead's throwaway researcher.
    pub(crate) fn prepare_model_for(
        &self,
        agent: &crate::agents::Agent,
        chosen: Option<&crate::models::ModelRef>,
    ) -> Result<Prep, String> {
        let ModelStatus::Ready(model) = self.providers.status(chosen.or(agent.model.as_ref()))
        else {
            return Err(format!(
                "{} has no model that can answer. Choose one first.",
                agent.name
            ));
        };
        let (endpoint, credential) = self.target_for(&model.provider)?;
        let workdir = agent.workdir.clone().map(PathBuf::from);
        let shell_dir = workdir
            .clone()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| ".".into());
        Ok(Prep {
            dry: None,
            endpoint,
            credential,
            who: self.providers.label_of(&model.provider),
            provider: model.provider,
            model: model.id,
            hooks: self.hooks_worker(agent, shell_dir.clone()),
            shell_dir,
            workdir,
            guard: self.guard.clone(),
            asker: crate::guard::ask::Asker::nobody(),
            trust_folder: agent.trust_workdir,
            blocked: agent.blocked.clone(),
            ask: Vec::new(),
            mcp: Vec::new(),
            channels: Vec::new(),
            flows: Vec::new(),
            crew: Vec::new(),
            outside: None,
            typesafe: crate::typesafe::Backends::default(),
            browser: None,
        })
    }

    /// Everything a run of `def` by `agent_id` needs, or why it cannot run. A step uses only
    /// built-in tools, which every agent has, so a workflow does not widen what an agent may do.
    fn prepare_flow(
        &self,
        agent_id: &str,
        own: Option<&str>,
        def: &Definition,
    ) -> Result<Prep, String> {
        let agent = self
            .roster
            .agent_ref(agent_id)
            .ok_or("That agent is gone.")?;
        let mut prep = self.prepare_model(agent_id)?;
        // The flows it calls are looked up among the workflows the agent running it may run.
        prep.flows = self.flow_closure(Some(agent_id), own, def)?;
        let mut used = crate::workflow::definition::tools_used(def);
        for w in &prep.flows {
            for t in crate::workflow::definition::tools_used(&w.definition) {
                if !used.contains(&t) {
                    used.push(t);
                }
            }
        }
        for name in used.iter().filter(|t| crate::mcp::is_tool(t)) {
            let (server, tool) = crate::mcp::resolve(&self.mcp.servers, name).ok_or_else(|| {
                format!("This workflow uses {name}, and no MCP server offers it now.")
            })?;
            if !server.enabled {
                return Err(format!(
                    "This workflow uses {name}, but {} is turned off on the MCP page.",
                    server.name
                ));
            }
            if let crate::mcp::Transport::Channel(kind) = server.transport {
                if crate::channels::tools::reach_for(&prep.channels, name).is_none() {
                    prep.channels.push(self.channel_reach(kind));
                }
                continue;
            }
            let account = if server.is_extension() {
                match self
                    .store
                    .as_ref()
                    .map(|db| db.extension_account(crate::extensions::google::PROVIDER))
                {
                    Some(Ok(Some(a))) => Some(a),
                    Some(Err(e)) => {
                        return Err(format!("The saved Google account could not be read: {e}"));
                    }
                    _ => {
                        return Err(format!(
                            "This workflow uses {name}, but there is no Google account. Add one on the Extensions page."
                        ));
                    }
                }
            } else {
                None
            };
            prep.mcp.push(McpTool {
                name: name.clone(),
                tool: tool.name.clone(),
                target: self.mcp_target_for(&server.id)?,
                account,
            });
        }
        if used.iter().any(|t| crate::typesafe::is_tool(t)) {
            let backends = self.backends()?;
            if let Some(name) = used
                .iter()
                .find(|t| crate::typesafe::is_tool(t) && backends.for_tool(t).is_none())
            {
                let why = crate::typesafe::Answerers::why_not(name);
                return Err(format!(
                    "This workflow uses {name}, but {why}. Connect one on the Providers page."
                ));
            }
            prep.typesafe = backends;
        }
        if used.iter().any(|t| t == crate::connector::NAME) {
            prep.browser = Some(self.connector.clone());
        }
        let team = self.team_named(def, &prep.flows);
        prep.crew = self.crew_for(agent_id, own.unwrap_or_default(), &team)?;
        let files = used.iter().any(|t| crate::files::is_file_tool(t));
        if files && prep.workdir.is_none() {
            return Err(format!(
                "{} has no working folder, which this workflow needs for files. Choose one in the agent's settings.",
                agent.name
            ));
        }
        Ok(prep)
    }

    /// The team members that `def` and the workflows it runs hand tasks to, by name, once each.
    fn team_named(&self, def: &Definition, others: &[Saved]) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let defs = std::iter::once(def).chain(others.iter().map(|w| &w.definition));
        for d in defs {
            if d.is_script() {
                for who in crate::workflow::script::uses(&d.script).agents {
                    if !names.iter().any(|n| n.eq_ignore_ascii_case(&who)) {
                        names.push(who);
                    }
                }
            }
            crate::workflow::definition::each_step(&d.steps, &mut |s| {
                if s.tool.as_deref() == Some(crate::tools::DELEGATE)
                    && let Some(who) = s
                        .args
                        .as_ref()
                        .and_then(|a| a.get("agent"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                    && !names.iter().any(|n| n.eq_ignore_ascii_case(who))
                {
                    names.push(who.to_owned());
                }
            });
        }
        names
    }

    /// The workflows that `def` runs, and those they run, each once: among those `agent_id` may
    /// run, or any with `None`. Errs, in words, for one that is not there, or that would end up
    /// running itself, or that is nested too deep. `own` is the workflow `def` belongs to, if it
    /// is saved.
    pub(crate) fn flow_closure(
        &self,
        agent_id: Option<&str>,
        own: Option<&str>,
        def: &Definition,
    ) -> Result<Vec<Saved>, String> {
        fn visit(
            app: &App,
            agent_id: Option<&str>,
            def: &Definition,
            chain: &mut Vec<String>,
            out: &mut Vec<Saved>,
        ) -> Result<(), String> {
            for name in crate::workflow::definition::flows_used(def) {
                let wf = match agent_id {
                    Some(a) => app.workflows_for(a).into_iter().find(|w| w.name.eq_ignore_ascii_case(&name)),
                    None => app.workflows.iter().find(|w| w.name.eq_ignore_ascii_case(&name)),
                }
                .ok_or_else(|| {
                    let anywhere = app.workflow_name_taken(&name, None);
                    match agent_id.and_then(|a| app.roster.agent_ref(a)) {
                        Some(a) if anywhere => format!(
                            "{} may not run the workflow {name:?}. Add it to that agent's workflows first.",
                            a.name
                        ),
                        _ => format!("There is no workflow called {name:?} to run."),
                    }
                })?;
                if chain.contains(&wf.id) {
                    return Err(format!("The workflow {name:?} would run itself."));
                }
                if chain.len() >= crate::workflow::definition::MAX_FLOW_DEPTH {
                    return Err(format!(
                        "Workflows may run inside each other {} deep at most.",
                        crate::workflow::definition::MAX_FLOW_DEPTH
                    ));
                }
                let live = wf
                    .live()
                    .ok_or_else(|| format!("The workflow {name:?} is not published."))?;
                if !out.iter().any(|w| w.id == wf.id) {
                    // What a run needs of a workflow it calls is its live copy, so that is what
                    // `definition` holds here.
                    out.push(Saved {
                        definition: live.clone(),
                        ..wf.clone()
                    });
                }
                chain.push(wf.id.clone());
                visit(app, agent_id, live, chain, out)?;
                chain.pop();
            }
            Ok(())
        }
        let mut out = Vec::new();
        let mut chain: Vec<String> = own.map(str::to_owned).into_iter().collect();
        visit(self, agent_id, def, &mut chain, &mut out)?;
        Ok(out)
    }

    // ---- learning

    /// Whether the open chat has done something a workflow could be made from.
    pub fn can_teach(&self) -> bool {
        self.current().is_some_and(|a| {
            let sid = &a.chat().id;
            !matches!(self.teaching.get(sid), Some(Teach::Working(_)))
                && !trace_of(&a.chat().messages).1.is_empty()
        })
    }

    /// Learns a workflow from the open chat. The draft appears in the chat when it is ready.
    pub fn teach_open(&mut self) {
        if let Some(sid) = self.current().map(|a| a.chat().id.clone()) {
            self.teach(&sid);
        }
    }

    pub(crate) fn teach(&mut self, sid: &str) {
        if matches!(self.teaching.get(sid), Some(Teach::Working(_))) {
            return;
        }
        let Some(agent) = self.roster.owner_of(sid) else {
            return;
        };
        let Some(chat) = agent.sessions.iter().find(|s| s.id == sid) else {
            return;
        };
        let (request, trace) = trace_of(&chat.messages);
        // Said now, not from the worker, so an agent that asked is told the truth straight away.
        if trace.is_empty() {
            self.teaching.insert(
                sid.to_owned(),
                Teach::Failed(compile::NOTHING_TO_LEARN.to_owned()),
            );
            return;
        }
        let into = Draft {
            session_id: sid.to_owned(),
            agent_id: agent.id.clone(),
            name: String::new(),
            goal: String::new(),
            definition: Definition::default(),
        };
        let prep = match self.prepare_model(&into.agent_id) {
            Ok(p) => p,
            Err(why) => {
                self.teaching.insert(sid.to_owned(), Teach::Failed(why));
                return;
            }
        };
        self.teaching.insert(
            sid.to_owned(),
            Teach::Working("Learning this from the chat…"),
        );
        let sid = sid.to_owned();
        self.spawn(
            move || {
                let cancel = AtomicBool::new(false);
                let model = |system: &str, message: &str| {
                    ask(&prep, &cancel, system, message).map(|c| c.text)
                };
                compile::compile(&model, &request, &trace, &into)
            },
            move |app, result| app.draft_ready(&sid, result),
        );
    }

    /// Changes the open chat's draft as typed in its card.
    pub fn refine_open(&mut self) {
        let Some(sid) = self.current().map(|a| a.chat().id.clone()) else {
            return;
        };
        let instruction = self.refine.text.trim().to_owned();
        let Some(draft) = self.drafts.get(&sid).cloned() else {
            return;
        };
        if instruction.is_empty() || matches!(self.teaching.get(&sid), Some(Teach::Working(_))) {
            return;
        }
        let prep = match self.prepare_model(&draft.agent_id) {
            Ok(p) => p,
            Err(why) => {
                self.teaching.insert(sid, Teach::Failed(why));
                return;
            }
        };
        self.refine = rune::TextEdit::new("");
        self.teaching
            .insert(sid.clone(), Teach::Working("Changing it…"));
        self.spawn(
            move || {
                let cancel = AtomicBool::new(false);
                let model = |system: &str, message: &str| {
                    ask(&prep, &cancel, system, message).map(|c| c.text)
                };
                compile::revise(&model, &draft, &instruction)
            },
            move |app, result| app.draft_ready(&sid, result),
        );
    }

    fn draft_ready(&mut self, sid: &str, result: Result<Draft, String>) {
        match result {
            Ok(draft) => {
                self.teaching.remove(sid);
                self.save("the workflow draft", |db| db.put_draft(&draft));
                self.drafts.insert(sid.to_owned(), draft);
                self.channel_workflow_ready(sid, None);
            }
            Err(why) => {
                self.channel_workflow_ready(sid, Some(&why));
                self.teaching.insert(sid.to_owned(), Teach::Failed(why));
            }
        }
    }

    /// Saves the open chat's draft as a workflow its agent may run.
    pub fn save_draft(&mut self) {
        if let Some(sid) = self.current().map(|a| a.chat().id.clone()) {
            self.save_draft_in(&sid);
        }
    }

    /// Saves chat `sid`'s draft as a workflow its agent may run, under its name or, if a workflow
    /// is called that, a numbered one. Returns the name it was saved under.
    pub(crate) fn save_draft_in(&mut self, sid: &str) -> Option<String> {
        let sid = sid.to_owned();
        let draft = self.drafts.remove(&sid)?;
        let mut name = draft.name.clone();
        let mut n = 1;
        while self.workflow_name_taken(&name, None) {
            n += 1;
            name = format!("{} {n}", draft.name);
        }
        let saved = Saved {
            id: new_id(),
            name,
            goal: draft.goal.clone(),
            // The user chose to save it from the chat it was taught in: it goes live as it is.
            published: Some(Published {
                definition: draft.definition.clone(),
                at: now(),
            }),
            definition: draft.definition,
            created_at: now(),
        };
        self.save("the workflow", |db| {
            db.insert_workflow(&saved)?;
            db.delete_draft(&sid)
        });
        self.teaching.remove(&sid);
        let name = saved.name.clone();
        self.list_workflow(&draft.agent_id, &saved.id, true);
        self.workflows.push(saved);
        self.workflows
            .sort_by_key(|w| (w.name.to_lowercase(), w.id.clone()));
        Some(name)
    }

    pub fn discard_draft(&mut self) {
        if let Some(sid) = self.current().map(|a| a.chat().id.clone()) {
            self.discard_draft_in(&sid);
        }
    }

    pub(crate) fn discard_draft_in(&mut self, sid: &str) {
        self.drafts.remove(sid);
        self.teaching.remove(sid);
        self.save("the workflow draft", |db| db.delete_draft(sid));
    }

    /// The agent called `teach_workflow`: learning starts, and the agent is told it has.
    pub(crate) fn run_teach_calls(&mut self, sid: &str) {
        let ids: Vec<String> = match self
            .roster
            .owner_of(sid)
            .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
            .and_then(|s| s.messages.last())
        {
            Some(Message::Assistant { tools, .. }) => tools
                .iter()
                .filter(|t| t.name == crate::tools::TEACH && t.output.is_none())
                .map(|t| t.id.clone())
                .collect(),
            _ => return,
        };
        for id in ids {
            self.teach(sid);
            let told = match self.teaching.get(sid) {
                Some(Teach::Failed(why)) => format!("Error: the workflow could not be learned: {why}"),
                _ => "Learning the workflow from this chat now. The person will see a draft to confirm or change; tell them it is on its way.".to_owned(),
            };
            self.resolve(sid, &id, told, true);
        }
    }

    // ---- running

    /// Starts a run of `wf` as `agent_id` on a worker. `done` hears how it ended, on the UI thread,
    /// with the run as recorded. Errs, in words, if it cannot start.
    /// Runs workflow `wf` in the background. A step a rule questions waits for your go-ahead on a
    /// card in `chat`, the chat whose agent ran it, or on the workflow's page.
    #[expect(
        clippy::too_many_arguments,
        reason = "each caller says who started it, where it asks and what follows"
    )]
    pub(crate) fn launch_flow<D>(
        &mut self,
        wf: &Saved,
        agent_id: &str,
        given: &Map<String, Value>,
        started_by: &str,
        chat: Option<&str>,
        cancel: Arc<AtomicBool>,
        done: D,
    ) -> Result<(), String>
    where
        D: FnOnce(&mut App, &RunRecord, Finish) + Send + 'static,
    {
        self.launch_flow_with(wf, agent_id, given, None, started_by, chat, cancel, done)
    }

    /// [`Self::launch_flow`], as started by a message when `started` is one.
    #[expect(
        clippy::too_many_arguments,
        reason = "each caller says who started it, where it asks and what follows"
    )]
    pub(crate) fn launch_flow_with<D>(
        &mut self,
        wf: &Saved,
        agent_id: &str,
        given: &Map<String, Value>,
        started: Option<engine::Started>,
        started_by: &str,
        chat: Option<&str>,
        cancel: Arc<AtomicBool>,
        done: D,
    ) -> Result<(), String>
    where
        D: FnOnce(&mut App, &RunRecord, Finish) + Send + 'static,
    {
        let def = wf.live().ok_or_else(|| {
            format!(
                "The workflow {:?} is not published. Publish it in the editor first.",
                wf.name
            )
        })?;
        // Only an agent that lists the workflow runs it: one taken off since (a schedule's) stops.
        if !self.workflows_for(agent_id).iter().any(|w| w.id == wf.id) {
            let who = self
                .roster
                .agent_ref(agent_id)
                .map_or("That agent", |a| a.name.as_str());
            return Err(format!(
                "{who} may not run the workflow {:?}. Add it to that agent's workflows first.",
                wf.name
            ));
        }
        let inputs = engine::bind_inputs(def, given)?;
        let at = match chat {
            Some(sid) => crate::guard::ask::Where::Chat(sid.to_owned()),
            None => crate::guard::ask::Where::Workflow(wf.id.clone()),
        };
        let mut prep = self.prep_run(def, Some(&wf.id), agent_id, at, &wf.name)?;
        if let Some(s) = &started {
            crate::channels::tools::bind(&mut prep.channels, &s.message);
        }
        let record = RunRecord {
            id: new_id(),
            workflow_id: wf.id.clone(),
            agent_id: Some(agent_id.to_owned()),
            started_by: started_by.to_owned(),
            status: RunStatus::Running,
            inputs: inputs.to_string(),
            output: String::new(),
            failed_step: String::new(),
            error: String::new(),
            steps: Vec::new(),
            input_tokens: 0,
            output_tokens: 0,
            started_at: now(),
            finished_at: None,
            pause: None,
        };
        self.save("the workflow run", |db| db.start_workflow_run(&record));
        let (name, def) = (wf.name.clone(), def.clone());
        let model = ModelRef::new(&prep.provider, &prep.model);
        let agent_name = self
            .roster
            .agent_ref(agent_id)
            .map(|a| a.name.clone())
            .unwrap_or_default();
        let agent_id = agent_id.to_owned();
        self.spawn_flow(
            prep,
            def.clone(),
            match started {
                Some(m) => Go::Started(inputs, m),
                None => Go::Fresh(inputs),
            },
            cancel,
            None,
            move |app, outcome| {
                let mut record = record;
                let who = Counted {
                    model: &model,
                    agent_id: &agent_id,
                    agent_name: &agent_name,
                    source: Source::Workflow,
                };
                let finish =
                    app.finish_flow(&mut record, &name, &def, &outcome, &who, Usage::default());
                done(app, &record, finish);
            },
        );
        Ok(())
    }

    /// Everything a run of `def` by `agent_id` needs, with a rule's questions put to the person
    /// through a card at `at`, or why it cannot run. `own` is the workflow's id if it is saved;
    /// `name` is what the card calls it.
    pub(crate) fn prep_run(
        &self,
        def: &Definition,
        own: Option<&str>,
        agent_id: &str,
        at: crate::guard::ask::Where,
        name: &str,
    ) -> Result<Prep, String> {
        let mut prep = Prep {
            asker: self.asker(at, name),
            ..self.prepare_flow(agent_id, own, def)?
        };
        for member in &mut prep.crew {
            member.ask_through(&prep.asker);
        }
        Ok(prep)
    }

    /// Runs `def` on a worker. `done` hears the outcome on the UI thread, after the sign-ins MCP
    /// servers renewed are kept and the tasks handed to team members are filed.
    pub(crate) fn spawn_flow<D>(
        &mut self,
        prep: Prep,
        def: Definition,
        go: Go,
        cancel: Arc<AtomicBool>,
        watch: Option<Watch>,
        done: D,
    ) where
        D: FnOnce(&mut App, Outcome) + Send + 'static,
    {
        self.spawn(
            move || work(&def, go, &prep, &cancel, watch.as_ref()),
            move |app, (outcome, renewed, handed)| {
                for (server, tokens) in renewed {
                    if crate::extensions::find(&server).is_some() {
                        app.ext_keep_tokens(tokens);
                    } else {
                        app.mcp_keep_tokens(&server, tokens, false);
                    }
                }
                for taken in handed {
                    app.record_taken(taken);
                }
                done(app, outcome);
            },
        );
    }

    /// Counts a run's model calls as `who`'s.
    pub(crate) fn count_flow_usage(&mut self, at: i64, u: Usage, who: &Counted) {
        if u.calls == 0 {
            return;
        }
        let t = Totals {
            calls: u.calls.into(),
            input: u.input.into(),
            output: u.output.into(),
            cache_read: u.cache_read.into(),
            cache_write: u.cache_write.into(),
            ..Totals::default()
        };
        self.save("the usage", |db| db.add_usage(at, who, &t));
    }

    /// Records how a run ended, or that it paused at a wait, counts the model calls it made since
    /// `earlier` as `who`'s, and says it in words for an agent that started it. `def` is what a
    /// paused run is saved with, so it goes on with the steps it was running.
    fn finish_flow(
        &mut self,
        record: &mut RunRecord,
        name: &str,
        def: &Definition,
        o: &Outcome,
        who: &Counted,
        earlier: Usage,
    ) -> Finish {
        record.steps = o.steps.clone();
        record.output = o.output.clone();
        record.input_tokens = o.usage.input;
        record.output_tokens = o.usage.output;
        record.pause = None;
        let finish = match &o.ending {
            Ending::Succeeded => {
                record.status = RunStatus::Succeeded;
                Finish::Done(format!(
                    "The workflow {name:?} succeeded after {} steps.\nOutput:\n{}",
                    o.steps.len(),
                    o.output
                ))
            }
            Ending::Failed { step, error } => {
                record.status = RunStatus::Failed;
                (record.failed_step, record.error) = (step.clone(), error.clone());
                Finish::Done(format!(
                    "The workflow {name:?} failed at step {step}: {error}"
                ))
            }
            Ending::Waiting {
                step,
                prompt,
                until,
            } => {
                record.status = RunStatus::Waiting;
                let pause = Pause {
                    step: step.clone(),
                    prompt: prompt.clone(),
                    until: *until,
                };
                record.pause = Some(pause.clone());
                Finish::Done(format!(
                    "The workflow {name:?} paused at step {step}: {prompt}. It goes on when the person answers on the Workflows page{}; what it makes after that does not come back here.",
                    if until.is_some() {
                        " or when the wait is over"
                    } else {
                        ""
                    }
                ))
            }
            Ending::Stopped => {
                record.status = RunStatus::Stopped;
                Finish::Stopped("The person stopped the workflow before it finished.".to_owned())
            }
        };
        match (&record.pause, &o.snapshot) {
            (Some(pause), Some(snapshot)) => {
                record.finished_at = None;
                self.save("the workflow run", |db| {
                    db.pause_workflow_run(record, pause, snapshot, def)
                });
            }
            _ => {
                record.finished_at = Some(now());
                self.save("the workflow run", |db| db.finish_workflow_run(record));
            }
        }
        let at = if earlier.calls == 0 {
            record.started_at
        } else {
            now()
        };
        self.count_flow_usage(at, o.usage.since(earlier), who);
        if self.route == Route::Workflows {
            self.reload_wf_runs();
        }
        finish
    }

    /// Answers the wait a run is at: it goes on, or fails there if `decision` is no. `by_you` says
    /// whether you pressed it or the delay ended; only you are told why it could not go on.
    pub fn answer_wait(
        &mut self,
        workflow_id: &str,
        run_id: &str,
        decision: Decision,
        by_you: bool,
    ) {
        let loaded = self.store.as_ref().map(|db| db.workflow_wait(run_id));
        let (_, snapshot, def) = match loaded {
            Some(Ok(Some(w))) => w,
            Some(Ok(None)) | None => {
                if by_you {
                    self.wf_notice = Some("That run is not waiting any more.".to_owned());
                }
                self.reload_wf_runs();
                return;
            }
            Some(Err(e)) => {
                self.wf_notice = Some(format!("The waiting run could not be read: {e}"));
                return;
            }
        };
        let Some(wf) = self.workflows.iter().find(|w| w.id == workflow_id).cloned() else {
            return;
        };
        if self.wf_jobs.contains_key(&wf.id) {
            if by_you {
                self.wf_notice =
                    Some("Another run of this workflow is going. Let it finish first.".to_owned());
            }
            return;
        }
        let Some(mut record) = self
            .store
            .as_ref()
            .and_then(|db| db.list_workflow_runs(&wf.id, 200).ok())
            .and_then(|runs| runs.into_iter().find(|r| r.id == run_id))
        else {
            return;
        };
        // It goes on as the agent that started it.
        let agent_id = record.agent_id.clone().unwrap_or_default();
        let at = crate::guard::ask::Where::Workflow(wf.id.clone());
        let prep = match self.prep_run(&def, Some(&wf.id), &agent_id, at, &wf.name) {
            Ok(p) => p,
            Err(why) => {
                if by_you {
                    self.wf_notice = Some(why);
                } else {
                    self.fail_wait(&wf, run_id, &why);
                }
                return;
            }
        };
        self.save("the workflow run", |db| db.clear_workflow_wait(run_id));
        record.status = RunStatus::Running;
        record.pause = None;
        self.wf_notice = None;
        let cancel = Arc::new(AtomicBool::new(false));
        self.wf_jobs.insert(wf.id.clone(), Arc::clone(&cancel));
        let model = ModelRef::new(&prep.provider, &prep.model);
        let agent_name = self
            .roster
            .agent_ref(&agent_id)
            .map(|a| a.name.clone())
            .unwrap_or_default();
        let earlier = snapshot.usage;
        let run_def = def.clone();
        self.spawn_flow(
            prep,
            def,
            Go::Resume(snapshot, decision),
            cancel,
            None,
            move |app, outcome| {
                app.wf_jobs.remove(&wf.id);
                let who = Counted {
                    model: &model,
                    agent_id: &agent_id,
                    agent_name: &agent_name,
                    source: Source::Workflow,
                };
                app.finish_flow(&mut record, &wf.name, &run_def, &outcome, &who, earlier);
                app.reload_wf_runs();
            },
        );
        self.reload_wf_runs();
    }

    /// A waiting run that cannot go on (nothing to run it with) ends as failed, saying why.
    fn fail_wait(&mut self, wf: &Saved, run_id: &str, why: &str) {
        let found = self
            .store
            .as_ref()
            .and_then(|db| db.list_workflow_runs(&wf.id, 200).ok())
            .and_then(|runs| runs.into_iter().find(|r| r.id == run_id));
        let Some(mut record) = found else {
            return;
        };
        self.save("the workflow run", |db| db.clear_workflow_wait(run_id));
        record.status = RunStatus::Failed;
        record.pause = None;
        record.error = why.to_owned();
        record.failed_step = String::new();
        record.finished_at = Some(now());
        self.save("the workflow run", |db| db.finish_workflow_run(&record));
        self.reload_wf_runs();
    }

    /// Ends a waiting run without going on: it is over, stopped.
    pub fn stop_wait(&mut self, workflow_id: &str, run_id: &str) {
        let found = self
            .store
            .as_ref()
            .and_then(|db| db.list_workflow_runs(workflow_id, 200).ok())
            .and_then(|runs| runs.into_iter().find(|r| r.id == run_id));
        let Some(mut record) = found else {
            return;
        };
        self.save("the workflow run", |db| db.clear_workflow_wait(run_id));
        record.status = RunStatus::Stopped;
        record.pause = None;
        record.finished_at = Some(now());
        self.save("the workflow run", |db| db.finish_workflow_run(&record));
        self.reload_wf_runs();
    }

    /// Goes on with every waiting run whose delay is over, as the half-minute tick finds them.
    pub fn resume_due(&mut self, now: i64) {
        let due = match self.store.as_ref().map(|db| db.due_workflow_waits(now)) {
            Some(Ok(due)) => due,
            _ => return,
        };
        for (run_id, workflow_id) in due {
            self.answer_wait(&workflow_id, &run_id, Decision::Go, false);
        }
    }

    /// The agent ran a script of steps: it works on a worker like a workflow, and only its last
    /// step's value goes back to the agent. Always handles the call, even to refuse it.
    pub(crate) fn start_script_call(&mut self, sid: &str, call_id: &str, args: &str) {
        let Some(agent_id) = self.roster.owner_of(sid).map(|a| a.id.clone()) else {
            return;
        };
        let tools = self.build_script_tools();
        let def = parse_script(args).and_then(|def| {
            if !def.is_script() {
                return Ok(def);
            }
            // What the check finds is said before anything runs, so the model can mend it.
            let result = |t: &str| self.script_result(t);
            let known = crate::workflow::script_check::Known {
                tools: &tools,
                result: &result,
                inputs: crate::workflow::script_check::Ty::Obj(Default::default(), true),
                message: false,
            };
            let found = crate::workflow::script_check::check(&def.script, &known).problems;
            if found.is_empty() {
                Ok(def)
            } else {
                let lines: Vec<String> = found.iter().map(ToString::to_string).collect();
                Err(format!(
                    "the code has problems, nothing ran: {}",
                    lines.join("; ")
                ))
            }
        });
        let prepared = def.and_then(|def| {
            let mut prep = self.prep_run(
                &def,
                None,
                &agent_id,
                crate::guard::ask::Where::Chat(sid.to_owned()),
                "script",
            )?;
            prep.outside = self.tainted.get(sid).cloned();
            let inputs = engine::bind_inputs(&def, &Map::new())?;
            Ok((def, prep, inputs))
        });
        let (def, prep, inputs) = match prepared {
            Ok(p) => p,
            Err(why) => {
                self.resolve(sid, call_id, format!("Error: {why}"), true);
                self.start_next_command(sid);
                return;
            }
        };
        let cancel = self.track(sid, call_id);
        let (sid, id) = (sid.to_owned(), call_id.to_owned());
        let model = ModelRef::new(&prep.provider, &prep.model);
        let agent_name = self
            .roster
            .agent_ref(&agent_id)
            .map(|a| a.name.clone())
            .unwrap_or_default();
        self.spawn_flow(prep, def, Go::Fresh(inputs), cancel, None, move |app, o| {
            let who = Counted {
                model: &model,
                agent_id: &agent_id,
                agent_name: &agent_name,
                source: Source::Workflow,
            };
            app.count_flow_usage(now(), o.usage, &who);
            app.command_done(&sid, &id, script_finish(&o));
        });
    }

    /// A team member working on its own wrote a script: runs it as `agent_id`, with its tools,
    /// questions raised in chat `chat`, and sends back what it gave. `outside` is the outside text
    /// the member had in view, which the run carries.
    pub(crate) fn start_worker_script(
        &mut self,
        agent_id: &str,
        chat: &str,
        args: &str,
        outside: Option<String>,
        cancel: Arc<AtomicBool>,
        reply: std::sync::mpsc::Sender<String>,
    ) {
        let prepared = parse_script(args).and_then(|def| {
            let mut prep = self.prep_run(
                &def,
                None,
                agent_id,
                crate::guard::ask::Where::Chat(chat.to_owned()),
                "script",
            )?;
            prep.outside = outside;
            let inputs = engine::bind_inputs(&def, &Map::new())?;
            Ok((def, prep, inputs))
        });
        let (def, prep, inputs) = match prepared {
            Ok(p) => p,
            Err(why) => {
                let _ = reply.send(format!("Error: {why}"));
                return;
            }
        };
        let model = ModelRef::new(&prep.provider, &prep.model);
        let (agent_id, agent_name) = (
            agent_id.to_owned(),
            self.roster
                .agent_ref(agent_id)
                .map(|a| a.name.clone())
                .unwrap_or_default(),
        );
        self.spawn_flow(prep, def, Go::Fresh(inputs), cancel, None, move |app, o| {
            let who = Counted {
                model: &model,
                agent_id: &agent_id,
                agent_name: &agent_name,
                source: Source::Workflow,
            };
            app.count_flow_usage(now(), o.usage, &who);
            let (Finish::Done(text) | Finish::Stopped(text)) = script_finish(&o);
            let _ = reply.send(text);
        });
    }

    /// The workflows `agent_id` may run: the ones it lists, in the order of the workflow list.
    pub(crate) fn workflows_for(&self, agent_id: &str) -> Vec<&Saved> {
        let listed = self
            .roster
            .agent_ref(agent_id)
            .map_or(&[][..], |a| a.workflows.as_slice());
        self.workflows
            .iter()
            .filter(|w| listed.contains(&w.id))
            .collect()
    }

    /// The agent a run of workflow `id` from the Workflows page uses: the one last picked in the
    /// editor if it may run it, else the first that may. `None` while no agent may.
    pub(crate) fn runner_for(&self, id: &str) -> Option<String> {
        let runners = self.roster.runners_of(id);
        runners
            .iter()
            .find(|a| a.id == self.wf_last_runner)
            .or_else(|| runners.first())
            .map(|a| a.id.clone())
    }

    /// What an agent is told about its saved workflows: each by name, what it is for and what it
    /// takes, and to run the one that fits before trying anything else. None while it has none.
    pub(crate) fn workflows_brief(&self, agent_id: &str) -> Option<String> {
        let lines: Vec<String> = self
            .workflows_for(agent_id)
            .into_iter()
            .map(|w| {
                let what = match w.goal.trim() {
                    "" => {
                        let steps: Vec<String> = w
                            .definition
                            .steps
                            .iter()
                            .map(crate::workflow::definition::plain)
                            .collect();
                        crate::runs::clip(&steps.join(" → "), 200).0
                    }
                    goal => goal.to_owned(),
                };
                let inputs: Vec<String> = w
                    .definition
                    .inputs
                    .iter()
                    .map(|(name, i)| {
                        let mut said = format!("{name}: {}", i.kind);
                        if !i.description.trim().is_empty() {
                            said.push_str(&format!(", {}", i.description.trim()));
                        }
                        if let Some(d) = &i.default {
                            said.push_str(&format!(
                                ", default {}",
                                crate::workflow::template::as_text(d)
                            ));
                        }
                        said
                    })
                    .collect();
                match inputs.is_empty() {
                    true => format!("- {:?}: {what}", w.name),
                    false => format!("- {:?}: {what} (inputs: {})", w.name, inputs.join("; ")),
                }
            })
            .collect();
        (!lines.is_empty()).then(|| format!("{WORKFLOWS_RULE}\n{}", lines.join("\n")))
    }

    /// The agent called `run_workflow`: starts it as a background job like a command, so the
    /// result goes back to the agent when it ends. Always handles the call, even to refuse it.
    pub(crate) fn start_workflow_call(&mut self, sid: &str, call_id: &str, args: &str) {
        let Some(agent_id) = self.roster.owner_of(sid).map(|a| a.id.clone()) else {
            return;
        };
        let (wf, given) = match self.workflow_called(&agent_id, args) {
            Ok(found) => found,
            Err(why) => {
                self.resolve(sid, call_id, why, true);
                self.start_next_command(sid);
                return;
            }
        };
        let cancel = self.track(sid, call_id);
        let (s, c) = (sid.to_owned(), call_id.to_owned());
        let started = self.launch_flow(
            &wf,
            &agent_id,
            &given,
            "agent",
            Some(sid),
            cancel,
            move |app, _, finish| {
                app.command_done(&s, &c, finish);
            },
        );
        if let Err(why) = started {
            self.commands.remove(sid);
            self.resolve(sid, call_id, format!("Error: {why}"), true);
            self.start_next_command(sid);
        }
    }

    /// A `run_workflow` call by a team member working on a task its lead handed over: starts the
    /// workflow as `agent_id`, asking at `chat`, and `reply` hears what the call answers. Stopping
    /// the task (`cancel`) stops the run.
    pub(crate) fn start_worker_workflow(
        &mut self,
        agent_id: &str,
        chat: &str,
        args: &str,
        cancel: Arc<AtomicBool>,
        reply: std::sync::mpsc::Sender<String>,
    ) {
        let (wf, given) = match self.workflow_called(agent_id, args) {
            Ok(found) => found,
            Err(why) => {
                let _ = reply.send(why);
                return;
            }
        };
        let back = reply.clone();
        let started = self.launch_flow(
            &wf,
            agent_id,
            &given,
            "agent",
            Some(chat),
            cancel,
            move |_, _, (Finish::Done(text) | Finish::Stopped(text))| {
                let _ = back.send(text);
            },
        );
        if let Err(why) = started {
            let _ = reply.send(format!("Error: {why}"));
        }
    }

    /// The workflow a `run_workflow` call by `agent_id` names, and the inputs it gives; else what
    /// to answer, listing the ones it has.
    fn workflow_called(
        &self,
        agent_id: &str,
        args: &str,
    ) -> Result<(Saved, Map<String, Value>), String> {
        let v: Value = serde_json::from_str(args).unwrap_or(Value::Null);
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let given = v
            .get("inputs")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let yours = self.workflows_for(agent_id);
        if let Some(wf) = yours.iter().find(|w| w.name.eq_ignore_ascii_case(&name)) {
            return Ok(((*wf).clone(), given));
        }
        let names: Vec<&str> = yours.iter().map(|w| w.name.as_str()).collect();
        let list = if names.is_empty() {
            "You have none saved.".to_owned()
        } else {
            format!("Yours are: {}.", names.join(", "))
        };
        Err(format!(
            "Error: you have no workflow called {name:?}. {list}"
        ))
    }

    /// The tools in `asking` that `def`'s steps call, and the steps of the workflows it runs, by
    /// the names people know them by. `home` is the agent running it: its workflows are the ones
    /// `flow` steps name.
    fn picked_in(
        &self,
        home: &str,
        own: Option<&str>,
        def: &Definition,
        asking: &[String],
    ) -> Vec<String> {
        if asking.is_empty() {
            return Vec::new();
        }
        let mut used = crate::workflow::definition::tools_used(def);
        for w in self.flow_closure(Some(home), own, def).unwrap_or_default() {
            used.extend(crate::workflow::definition::tools_used(&w.definition));
        }
        let mut picked: Vec<String> = Vec::new();
        for t in used.iter().filter(|t| asking.contains(t)) {
            let label = crate::tools::shown(t, &self.mcp.servers).label;
            if !picked.contains(&label) {
                picked.push(label);
            }
        }
        picked
    }

    /// Why saved workflow `wf` waits once before it starts, when `agent_id`, asking about
    /// `asking`, runs it.
    pub(crate) fn workflow_asks(
        &self,
        agent_id: &str,
        wf: &Saved,
        asking: &[String],
    ) -> Option<crate::guard::actions::Finding> {
        crate::guard::approvals::steps_ask(&self.picked_in(
            agent_id,
            Some(&wf.id),
            &wf.definition,
            asking,
        ))
    }

    /// Why `agent_id`'s `run_workflow` or `script` call waits once, before it starts: its steps use
    /// tools in `asking`, the ones it chose to approve. None for any other call.
    pub(crate) fn steps_held(
        &self,
        agent_id: &str,
        name: &str,
        args: &str,
        asking: &[String],
    ) -> Option<crate::guard::actions::Finding> {
        if asking.is_empty() {
            return None;
        }
        match name {
            crate::tools::RUN_WORKFLOW => {
                let (wf, _) = self.workflow_called(agent_id, args).ok()?;
                self.workflow_asks(agent_id, &wf, asking)
            }
            crate::tools::SCRIPT => {
                let def = parse_script(args).ok()?;
                crate::guard::approvals::steps_ask(&self.picked_in(agent_id, None, &def, asking))
            }
            _ => None,
        }
    }

    /// Why each of `agent_id`'s workflows waits once before it starts, by its name in lower case,
    /// for the ones whose steps use tools in `asking`.
    pub(crate) fn workflows_asking(
        &self,
        agent_id: &str,
        asking: &[String],
    ) -> std::collections::HashMap<String, crate::guard::actions::Finding> {
        self.workflows_for(agent_id)
            .into_iter()
            .filter_map(|w| {
                Some((
                    w.name.to_lowercase(),
                    self.workflow_asks(agent_id, w, asking)?,
                ))
            })
            .collect()
    }

    // ---- the Workflows page

    fn open_workflow(&self) -> Option<&Saved> {
        let id = self.wf_open.as_ref()?;
        self.workflows.iter().find(|w| &w.id == id)
    }

    /// Reads workflows again when the page opens, keeping the open one if it is still there.
    pub(crate) fn reload_workflows(&mut self) {
        self.load_workflows();
        let keep = self
            .wf_open
            .clone()
            .filter(|id| self.workflows.iter().any(|w| &w.id == id))
            .or_else(|| self.workflows.first().map(|w| w.id.clone()));
        match keep {
            Some(id) => self.select_workflow(&id),
            None => {
                self.wf_open = None;
                self.wf_runs.clear();
            }
        }
    }

    pub fn select_workflow(&mut self, id: &str) {
        self.wf_open = Some(id.to_owned());
        self.wf_notice = None;
        self.wf_confirm = false;
        self.wf_inputs = self
            .open_workflow()
            .map(|w| {
                w.definition
                    .inputs
                    .iter()
                    .map(|(name, input)| {
                        let start = input
                            .default
                            .as_ref()
                            .map(crate::workflow::template::as_text)
                            .unwrap_or_default();
                        (name.clone(), rune::TextEdit::new(start))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.reload_wf_runs();
    }

    pub(crate) fn reload_wf_runs(&mut self) {
        let (Some(id), Some(db)) = (self.wf_open.clone(), &self.store) else {
            return;
        };
        match db.list_workflow_runs(&id, 50) {
            Ok(runs) => {
                self.wf_runs = runs;
                self.wf_run = self.wf_run.min(self.wf_runs.len().saturating_sub(1));
            }
            Err(e) => eprintln!("oido: could not read workflow runs: {e}"),
        }
    }

    /// Runs the open workflow with the inputs typed on the page.
    pub fn run_open_workflow(&mut self) {
        let Some(wf) = self.open_workflow().cloned() else {
            return;
        };
        if self.wf_jobs.contains_key(&wf.id) {
            return;
        }
        let given: Map<String, Value> = self
            .wf_inputs
            .iter()
            .map(|(name, edit)| (name.clone(), Value::String(edit.text.clone())))
            .collect();
        let Some(agent_id) = self.runner_for(&wf.id) else {
            self.wf_notice = Some(
                "No agent may run this workflow yet. Choose one in the editor first.".to_owned(),
            );
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.wf_jobs.insert(wf.id.clone(), Arc::clone(&cancel));
        self.wf_notice = None;
        let id = wf.id.clone();
        let started = self.launch_flow(
            &wf,
            &agent_id,
            &given,
            "you",
            None,
            cancel,
            move |app, _, _| {
                app.wf_jobs.remove(&id);
                app.reload_wf_runs();
            },
        );
        if let Err(why) = started {
            self.wf_jobs.remove(&wf.id);
            self.wf_notice = Some(why);
        } else {
            self.reload_wf_runs();
            self.wf_run = 0;
        }
    }

    pub fn stop_open_workflow(&mut self) {
        if let Some(flag) = self.wf_open.as_ref().and_then(|id| self.wf_jobs.get(id)) {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Deletes the open workflow, after a second press.
    pub fn delete_open_workflow(&mut self) {
        if !self.wf_confirm {
            self.wf_confirm = true;
            return;
        }
        let Some(id) = self.wf_open.take() else {
            return;
        };
        self.save("the workflow", |db| db.delete_workflow(&id));
        self.wf_confirm = false;
        self.reload_workflows();
    }

    pub fn cancel_delete_workflow(&mut self) {
        self.wf_confirm = false;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rune::TextEdit;

    use super::*;
    use crate::model::{Outcome, ToolCall};
    use crate::testing::{EVENTS, TempDb, app_with_server, call_stream, text_stream};
    use crate::workflow::definition::Step;
    use crate::workflow::pause::Decision;

    /// Saves the example workflows, live, for the open agent to run.
    fn add_examples(app: &mut App) {
        let agent = app.roster.current().unwrap().id.clone();
        for e in crate::workflow::examples::all() {
            let w = Saved {
                id: new_id(),
                name: e.name.to_owned(),
                goal: e.goal.to_owned(),
                published: Some(Published {
                    definition: e.definition.clone(),
                    at: now(),
                }),
                definition: e.definition,
                created_at: now(),
            };
            app.save("the workflow", |db| db.insert_workflow(&w));
            app.list_workflow(&agent, &w.id, true);
        }
        app.reload_workflows();
    }

    #[test]
    fn an_agent_is_told_its_own_saved_workflows_and_to_run_the_one_that_fits_first() {
        let mut app = crate::testing::samples();
        let me = app.roster.current().unwrap().id.clone();
        app.workflows.clear();
        assert!(
            app.workflows_brief(&me).is_none(),
            "nothing said with none saved"
        );
        let saved = |name: &str, goal: &str, def: Value| Saved {
            id: name.into(),
            name: name.into(),
            goal: goal.into(),
            definition: serde_json::from_value(def).unwrap(),
            created_at: 0,
            published: None,
        };
        app.workflows.push(saved(
            "Email Summery",
            "Sumurize important emails",
            json!({"inputs": {"n": {"type": "number", "default": 5}},
                   "steps": [{"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "x"}}]}),
        ));
        app.workflows.push(saved(
            "Tidy",
            "",
            json!({"steps": [{"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "ls docs"}}]}),
        ));
        app.workflows
            .push(saved("Not mine", "x", json!({"steps": []})));
        assert!(
            app.workflows_brief(&me).is_none(),
            "nothing said while it lists none"
        );
        app.roster.agent_mut(&me).unwrap().workflows = vec!["Email Summery".into(), "Tidy".into()];
        let told = app.workflows_brief(&me).unwrap();
        assert!(
            told.contains(
                "\"Email Summery\": Sumurize important emails (inputs: n: number, default 5)"
            ),
            "{told}"
        );
        assert!(
            told.contains("\"Tidy\": Run ls docs"),
            "no goal: its steps in words\n{told}"
        );
        assert!(
            told.contains("run_workflow") && told.contains("without asking"),
            "{told}"
        );
        assert!(!told.contains("Not mine"), "only the ones it lists\n{told}");
    }

    fn tool_step(id: &str, command: &str, bind: &str) -> Step {
        Step {
            id: id.into(),
            kind: "tool".into(),
            tool: Some("shell".into()),
            args: json!({"command": command}).as_object().cloned(),
            bind: Some(bind.into()),
            ..Step::default()
        }
    }

    /// `w` under another name, saved.
    fn rename(app: &mut App, w: Saved, name: &str) -> Saved {
        let w = Saved {
            name: name.into(),
            ..w
        };
        app.save("w", |db| db.update_workflow(&w));
        app.workflows.retain(|x| x.id != w.id);
        app.workflows.push(w.clone());
        w
    }

    fn save_workflow(app: &mut App, steps: Vec<Step>, inputs: Value) -> Saved {
        let w = Saved {
            id: new_id(),
            name: "Say it".into(),
            goal: "Says it.".into(),
            definition: Definition {
                script: String::new(),
                inputs: serde_json::from_value(inputs).unwrap(),
                steps,
                success: String::new(),
                trigger: Default::default(),
            },
            created_at: now(),
            published: None,
        }
        .published_as_is();
        app.save("w", |db| db.insert_workflow(&w));
        let me = app.current().unwrap().id.clone();
        app.list_workflow(&me, &w.id, true);
        app.workflows.push(w.clone());
        w
    }

    #[test]
    fn what_a_chat_did_is_the_trace_without_unfinished_calls_or_the_workflow_tools_themselves() {
        let call = |name: &str, id: &str, out: Option<&str>| ToolCall {
            name: name.into(),
            summary: String::new(),
            output: out.map(str::to_owned),
            id: id.into(),
            args: "{}".into(),
            trip: None,
            outside: None,
        };
        let reply = |tools| Message::Assistant {
            text: String::new(),
            thinking: String::new(),
            thought_secs: None,
            tools,
            approval: None,
            stats: None,
            run: None,
            outcome: Outcome::Done,
        };
        let (request, trace) = trace_of(&[
            Message::User("old".into()),
            Message::Divider("Context cleared".into()),
            Message::User("first".into()),
            reply(vec![
                call("shell", "a", Some("exit code: 0")),
                call("shell", "b", None),
                call("teach_workflow", "c", Some("ok")),
            ]),
            reply(vec![
                call("ask_user_question", "d", Some("Blue")),
                call("storage.read", "", Some("sample")),
            ]),
            reply(vec![
                call("skill", "e", Some("how to")),
                call("delegate", "f", Some("team answer")),
                call("typesafe_score", "g", Some("7")),
                call("mcp__news__fetch", "h", Some("page")),
            ]),
            Message::User("second".into()),
        ]);
        assert_eq!(request, "first\n\nsecond");
        assert_eq!(
            trace.iter().map(|t| t.tool.as_str()).collect::<Vec<_>>(),
            [
                "shell",
                "ask_user_question",
                "delegate",
                "typesafe_score",
                "mcp__news__fetch"
            ]
        );
    }

    #[test]
    fn a_workflow_is_taught_from_a_chat_changed_in_words_saved_and_still_there_after_a_restart() {
        let compiled = r#"{"name":"Say hi","goal_summary":"Says hi.","definition":{"steps":[{"id":"say","kind":"tool","tool":"shell","args":{"command":"echo hi-from-chat"},"bind":"out"}]}}"#;
        let revised = r#"{"name":"Say hi and bye","goal_summary":"Says both.","definition":{"steps":[{"id":"say","kind":"tool","tool":"shell","args":{"command":"echo hi; echo bye"},"bind":"out"}]}}"#;
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream("shell", json!({"command": "echo hi-from-chat"})),
                ),
                (200, EVENTS, text_stream("Done.")),
                (200, EVENTS, text_stream(compiled)),
                (200, EVENTS, text_stream(revised)),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        assert!(!app.can_teach(), "nothing to learn from yet");
        app.composer.edit = TextEdit::new("show me hi");
        app.send();
        let _ = (seen.recv().unwrap(), seen.recv().unwrap());
        assert!(app.can_teach());

        app.teach_open();
        let asked = seen.recv().unwrap();
        assert!(
            asked.contains("the user asked")
                && asked.contains("show me hi")
                && asked.contains("echo hi-from-chat"),
            "{asked}"
        );
        let sid = app.current().unwrap().chat().id.clone();
        assert!(app.teaching.is_empty());
        assert_eq!(app.drafts[&sid].name, "Say hi");

        app.refine = TextEdit::new("also say bye");
        app.refine_open();
        assert!(seen.recv().unwrap().contains("also say bye"));
        assert_eq!(app.drafts[&sid].name, "Say hi and bye");
        assert!(app.refine.text.is_empty());

        app.save_draft();
        assert!(app.drafts.is_empty() && app.workflows.len() == 1);
        assert_eq!(app.workflows[0].name, "Say hi and bye");
        drop(app);

        let app = db.open();
        assert_eq!(app.workflows.len(), 1);
        assert!(app.drafts.is_empty(), "a saved draft is not left behind");
    }

    #[cfg(unix)]
    #[test]
    fn a_workflow_runs_from_its_page_with_inputs_and_the_model_only_writes_what_it_is_asked_to() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(&db, vec![(200, EVENTS, text_stream("HELLO!"))]);
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        let generate = Step {
            id: "shout".into(),
            kind: "generate".into(),
            instruction: Some("Shout {{said.stdout}}".into()),
            ..Step::default()
        };
        save_workflow(
            &mut app,
            vec![tool_step("echo", "echo {{inputs.word}}", "said"), generate],
            json!({"word": {"type": "string", "default": "hey"}}),
        );
        app.go(Route::Workflows);
        assert_eq!(app.wf_inputs[0].1.text, "hey", "the default is filled in");
        app.wf_inputs[0].1 = TextEdit::new("hello");
        app.run_open_workflow();

        let prompt = seen.recv().unwrap();
        assert!(
            prompt.contains("«said.stdout»") && prompt.contains("hello"),
            "{prompt}"
        );
        assert!(app.wf_jobs.is_empty() && app.wf_notice.is_none());
        let run = &app.wf_runs[0];
        assert_eq!(
            (run.status, run.started_by.as_str(), run.output.as_str()),
            (RunStatus::Succeeded, "you", "HELLO!")
        );
        assert_eq!(run.steps.len(), 2);
        assert!(run.steps[0].output.contains("hello"));
        assert!(run.inputs.contains("hello"));
    }

    #[cfg(unix)]
    #[test]
    fn the_example_scripts_given_for_a_list_and_judge_task_are_valid_and_keep_the_best() {
        for example in [
            crate::delegate::BULK_EXAMPLE,
            crate::delegate::BULK_EXAMPLE_TYPESAFE,
        ] {
            let json = example.replace("<list tool>", "mcp__gmail__search");
            let def = parse_script(&json).unwrap();
            // The last step, over rounds as the loop gives them.
            let round = |n: usize, yes: bool| json!({"subject": format!("s{n}"), "from": "f", "important": yes, "p": if yes { 0.9 - n as f64 / 100.0 } else { 0.1 }});
            let each: Vec<Value> = (0..8).map(|n| round(n, n % 4 != 3)).collect();
            let scope = crate::workflow::template::scope_of([("each".to_owned(), json!(each))]);
            let ev = crate::workflow::expr::Evaluator::new(&Arc::new(AtomicBool::new(false)));
            let top = ev
                .run(&scope, def.steps[2].script.as_deref().unwrap())
                .unwrap();
            let subjects: Vec<&str> = top
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["subject"].as_str().unwrap())
                .collect();
            assert_eq!(subjects, ["s0", "s1", "s2", "s4", "s5"], "{example}");
        }
    }

    #[test]
    fn a_judging_step_that_names_nothing_is_shown_what_the_step_before_it_read() {
        let def = parse_script(
            r#"{"steps":[{"id":"each","kind":"for_each","over":"[1,2]","as":"n","steps":[
                {"id":"read","kind":"code","script":"n"},
                {"id":"judge","kind":"generate","instruction":"Is it big?"},
                {"id":"judge2","kind":"generate","instruction":"Is {{read}} odd?"}]}]}"#,
        )
        .unwrap();
        let body = &def.steps[0].steps;
        assert_eq!(
            body[1].instruction.as_deref(),
            Some("Is it big?\n\n{{read}}")
        );
        assert_eq!(body[2].instruction.as_deref(), Some("Is {{read}} odd?"));
    }

    #[test]
    fn steps_sent_as_text_holding_json_are_read_as_the_list() {
        let steps = r#"[{"id":"a","kind":"code","script":"1"}]"#;
        let as_text = json!({ "steps": steps }).to_string();
        assert_eq!(parse_script(&as_text).unwrap().steps.len(), 1);
        let wrapped = json!({ "steps": format!("{{\"steps\":{steps}}}") }).to_string();
        assert_eq!(parse_script(&wrapped).unwrap().steps.len(), 1);
        let bad = json!({ "steps": "not json" }).to_string();
        assert!(parse_script(&bad).unwrap_err().contains("not valid JSON"));
        // A step left open is shown where it is.
        let open = json!({ "steps": r#"[{"id":"a","kind":"tool","args":{"x":1}, {"id":"b"}]"# })
            .to_string();
        let told = parse_script(&open).unwrap_err();
        assert!(told.contains(r#"{"x":1}, {"#), "{told}");
    }

    #[test]
    fn a_script_that_mixes_up_where_braces_go_is_mended() {
        let def = parse_script(
            r#"{"steps":[{"id":"list","kind":"code","script":"[1,2]"},
                {"id":"each","kind":"for_each","over":"{{list}}","as":"n","steps":[
                    {"id":"one","kind":"tool","tool":"shell","args":{"command":"echo n","note":"keep me"}}]}]}"#,
        )
        .unwrap();
        assert_eq!(def.steps[1].over.as_deref(), Some("list"));
        let args = def.steps[1].steps[0].args.as_ref().unwrap();
        assert_eq!(args["command"], "echo n");
        assert_eq!(args["note"], "keep me");
        let def = parse_script(
            r#"{"steps":[{"id":"list","kind":"code","script":"[1]"},
                {"id":"each","kind":"for_each","over":"list","as":"n","steps":[
                    {"id":"one","kind":"tool","tool":"shell","args":{"command":"n"}}]}]}"#,
        )
        .unwrap();
        assert_eq!(
            def.steps[1].steps[0].args.as_ref().unwrap()["command"],
            "{{n}}"
        );
    }

    #[test]
    fn a_script_step_without_bind_is_bound_to_its_id_even_inside_a_loop() {
        let def = parse_script(
            r#"{"steps":[{"id":"list","kind":"code","script":"[1,2]"},
                {"id":"each","kind":"for_each","over":"list","steps":[
                    {"id":"one","kind":"code","script":"item"}]}]}"#,
        )
        .unwrap();
        assert_eq!(def.steps[0].bind.as_deref(), Some("list"));
        assert_eq!(def.steps[1].bind.as_deref(), Some("each"));
        assert_eq!(def.steps[1].steps[0].bind.as_deref(), Some("one"));
    }

    #[test]
    fn a_step_can_call_an_mcp_tool_and_a_tool_that_is_gone_or_off_stops_the_run_before_it_starts() {
        let script =
            std::env::temp_dir().join(format!("oido-flow-mcp-{}.sh", uuid::Uuid::new_v4()));
        std::fs::write(&script, crate::mcp::client::tests::fake_script()).unwrap();
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(&db, vec![]);
        app.mcp_set_kind(crate::mcp::Kind::Local);
        app.mcp.form.name = TextEdit::new("Fake server");
        app.mcp.form.command = TextEdit::new("sh");
        app.mcp.form.args = TextEdit::new(script.display().to_string());
        app.mcp_add();
        app.mcp_add();
        let server = app.mcp.servers[0].clone();
        let tool = "mcp__fake_server__echo";
        let call = Step {
            id: "ping".into(),
            kind: "tool".into(),
            tool: Some(tool.into()),
            args: json!({"text": "hi"}).as_object().cloned(),
            bind: Some("got".into()),
            ..Step::default()
        };
        let keep = Step {
            id: "keep".into(),
            kind: "set".into(),
            values: Some([("said".to_owned(), "got".to_owned())].into()),
            bind: Some("kept".into()),
            ..Step::default()
        };
        let w = save_workflow(&mut app, vec![call, keep], json!({}));
        app.go(Route::Workflows);
        app.run_open_workflow();
        let run = &app.wf_runs[0];
        assert_eq!(run.status, RunStatus::Succeeded, "{}", run.error);
        assert!(run.output.contains("pong"), "{}", run.output);

        // Turned off, or no longer offered, it is said before anything runs.
        app.mcp_toggle(&server.id);
        let why = app
            .prepare_flow(
                &app.current().unwrap().id.clone(),
                Some(&w.id),
                &w.definition,
            )
            .err()
            .unwrap();
        assert!(why.contains("turned off"), "{why}");
        app.mcp_remove(&server.id);
        let why = app
            .prepare_flow(
                &app.current().unwrap().id.clone(),
                Some(&w.id),
                &w.definition,
            )
            .err()
            .unwrap();
        assert!(why.contains("no MCP server offers"), "{why}");
        let _ = std::fs::remove_file(script);
    }

    #[test]
    fn a_step_sends_on_a_channel_to_the_owner_and_only_sends_are_allowed() {
        use crate::channels::{Link, Out, Paired};
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(&db, vec![]);
        app.channels.telegram.bot = Some("oido_bot".into());
        app.channels.telegram.users.push(Paired {
            id: "42".into(),
            name: "Ada".into(),
            handle: None,
            agent: None,
            trusted: true,
        });
        app.rebuild_channel_servers();
        let (tx, rx) = std::sync::mpsc::channel::<Out>();
        let (told_tx, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for out in rx {
                if let Out::Tell { to, text, reply } = out {
                    reply.answer(Ok(()));
                    let _ = told_tx.send((to.chat, text));
                }
            }
        });
        app.channels.telegram.link = Some(Link::new(Arc::new(AtomicBool::new(false)), tx));
        let step = |tool: &str| Step {
            id: "tell".into(),
            kind: "tool".into(),
            tool: Some(tool.into()),
            args: json!({"text": "Done."}).as_object().cloned(),
            ..Step::default()
        };
        save_workflow(
            &mut app,
            vec![step("mcp__telegram__send_message")],
            json!({}),
        );
        app.go(Route::Workflows);
        app.run_open_workflow();
        let run = &app.wf_runs[0];
        assert_eq!(run.status, RunStatus::Succeeded, "{}", run.error);
        assert_eq!(
            told.recv_timeout(std::time::Duration::from_secs(3))
                .unwrap(),
            ("42".to_owned(), "Done.".to_owned())
        );

        // Lists and reads come from what the channel heard, taken when the run starts.
        app.save("log", |db| {
            db.log_channel_message(
                crate::channels::Kind::Telegram,
                &crate::channels::Logged {
                    chat: "42".into(),
                    chat_name: None,
                    sender: "42".into(),
                    sender_name: "Ada".into(),
                    at: now(),
                    text: "Lunch at one?".into(),
                    file: None,
                    msg_id: Some("m1".into()),
                },
            )
        });
        let tool_step = |id: &str, tool: &str, bind: &str| Step {
            id: id.into(),
            kind: "tool".into(),
            tool: Some(tool.into()),
            args: Some(Default::default()),
            bind: Some(bind.into()),
            ..Step::default()
        };
        let w = save_workflow(
            &mut app,
            vec![
                tool_step("who", "mcp__telegram__list_contacts", "who"),
                tool_step("read", "mcp__telegram__read_messages", "heard"),
            ],
            json!({}),
        );
        app.wf_open = Some(w.id.clone());
        app.run_open_workflow();
        let run = app.wf_runs.iter().find(|r| r.workflow_id == w.id).unwrap();
        assert_eq!(run.status, RunStatus::Succeeded, "{}", run.error);
        assert!(run.output.contains("Lunch at one?"), "{}", run.output);
    }

    #[test]
    fn a_step_reaches_an_extension_through_its_account_not_as_a_server() {
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(&db, vec![]);
        app.ext.settings.insert(
            "gmail".into(),
            crate::store::Setting {
                enabled: true,
                ..Default::default()
            },
        );
        app.rebuild_extension_servers();
        let call = Step {
            id: "find".into(),
            kind: "tool".into(),
            tool: Some("mcp__gmail__search".into()),
            args: json!({"query": "is:unread"}).as_object().cloned(),
            bind: Some("mail".into()),
            ..Step::default()
        };
        let w = save_workflow(&mut app, vec![call], json!({}));
        // No Google account: said before the run, in words about the account.
        let why = app
            .prepare_flow(
                &app.current().unwrap().id.clone(),
                Some(&w.id),
                &w.definition,
            )
            .err()
            .unwrap();
        assert!(why.contains("no Google account"), "{why}");
        // With one, the call is carried by its sign-in, not by the server client.
        let account = crate::extensions::google::Account::default();
        app.store
            .as_ref()
            .unwrap()
            .save_extension_account(crate::extensions::google::PROVIDER, &account)
            .unwrap();
        let prep = app
            .prepare_flow(
                &app.current().unwrap().id.clone(),
                Some(&w.id),
                &w.definition,
            )
            .unwrap();
        assert!(prep.mcp[0].account.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_workflow_runs_another_of_the_same_agent_and_one_that_would_run_itself_is_refused() {
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(&db, vec![]);
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        let inner = save_workflow(
            &mut app,
            vec![tool_step("say", "echo inner-{{inputs.n}}", "o")],
            json!({"n": {"type": "string"}}),
        );
        let inner = rename(&mut app, inner, "Inner");
        let outer_call = Step {
            id: "call".into(),
            kind: "flow".into(),
            workflow: Some("inner".into()),
            inputs: json!({"n": "7"}).as_object().cloned(),
            bind: Some("r".into()),
            ..Step::default()
        };
        let outer = save_workflow(&mut app, vec![outer_call], json!({}));
        let outer = rename(&mut app, outer, "Outer");
        app.go(Route::Workflows);
        app.select_workflow(&outer.id);
        app.run_open_workflow();
        let run = &app.wf_runs[0];
        assert_eq!(run.status, RunStatus::Succeeded, "{}", run.error);
        assert!(run.output.contains("inner-7"), "{}", run.output);
        assert_eq!(run.steps.len(), 2);
        assert_eq!(run.steps[1].path, "0.flow.0");

        // Inner now runs Outer: neither may be saved or run that way.
        let calls_outer = Step {
            id: "back".into(),
            kind: "flow".into(),
            workflow: Some("outer".into()),
            bind: Some("b".into()),
            ..Step::default()
        };
        let inner_wf = app.workflows.iter_mut().find(|w| w.id == inner.id).unwrap();
        inner_wf.definition.steps.push(calls_outer.clone());
        inner_wf
            .published
            .as_mut()
            .unwrap()
            .definition
            .steps
            .push(calls_outer);
        let why = app
            .prepare_flow(
                &app.current().unwrap().id.clone(),
                Some(&outer.id),
                &outer.definition,
            )
            .err()
            .unwrap();
        assert!(why.contains("would run itself"), "{why}");
        let why = app
            .flow_closure(
                Some(&app.current().unwrap().id.clone()),
                None,
                &outer.definition,
            )
            .err()
            .unwrap();
        assert!(
            why.contains("would run itself") || why.contains("deep"),
            "{why}"
        );
        // One that does not exist is said too.
        let lost = Definition {
            script: String::new(),
            steps: vec![Step {
                id: "x".into(),
                kind: "flow".into(),
                workflow: Some("Nothing".into()),
                bind: Some("n".into()),
                ..Step::default()
            }],
            ..Definition::default()
        };
        let why = app
            .flow_closure(Some(&app.current().unwrap().id.clone()), None, &lost)
            .err()
            .unwrap();
        assert!(why.contains("no workflow called \"Nothing\""), "{why}");
    }

    #[cfg(unix)]
    #[test]
    fn a_step_can_hand_a_task_to_a_team_member_whose_answer_comes_back_and_whose_run_is_recorded() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(&db, vec![(200, EVENTS, text_stream("Ann says hi"))]);
        let mut ann = crate::agents::Agent::blank(new_id());
        ann.name = "Ann".into();
        ann.description = "Greets people.".into();
        ann.model = app.current().unwrap().model.clone();
        app.roster.current_mut().unwrap().subagents.push(ann);
        let hand = Step {
            id: "hand".into(),
            kind: "tool".into(),
            tool: Some(crate::tools::DELEGATE.into()),
            args: json!({"agent": "ann", "task": "Greet {{inputs.who}}"})
                .as_object()
                .cloned(),
            bind: Some("greeting".into()),
            ..Step::default()
        };
        save_workflow(
            &mut app,
            vec![hand],
            json!({"who": {"type": "string", "default": "Bo"}}),
        );
        app.go(Route::Workflows);
        app.run_open_workflow();

        let asked = seen.try_recv().unwrap();
        assert!(asked.contains("greet bo"), "{asked}");
        let run = &app.wf_runs[0];
        assert_eq!(run.status, RunStatus::Succeeded, "{}", run.error);
        assert!(run.output.contains("Ann says hi"), "{}", run.output);
        let filed = app.store.as_ref().unwrap().list_runs(10).unwrap();
        assert!(
            filed
                .iter()
                .any(|r| r.agent_name == "Ann" && r.title.contains("Greet Bo")),
            "{:?}",
            filed.iter().map(|r| &r.title).collect::<Vec<_>>()
        );

        // Someone who is not on the team is said before anything runs.
        let stranger = Step {
            id: "oops".into(),
            kind: "tool".into(),
            tool: Some(crate::tools::DELEGATE.into()),
            args: json!({"agent": "Zed", "task": "x"}).as_object().cloned(),
            bind: Some("z".into()),
            ..Step::default()
        };
        let w = save_workflow(&mut app, vec![stranger], json!({}));
        let why = app
            .prepare_flow(
                &app.current().unwrap().id.clone(),
                Some(&w.id),
                &w.definition,
            )
            .err()
            .unwrap();
        assert!(why.contains("no agent has that name"), "{why}");
    }

    #[cfg(unix)]
    #[test]
    fn a_step_can_hand_a_task_to_any_agent_and_wait_for_the_answer_or_just_start_it() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, EVENTS, text_stream("Cy answers")),
                (200, EVENTS, text_stream("Cy answers later")),
            ],
        );
        // Cy is another agent of the roster, not on the first one's team.
        let mut cy = crate::agents::Agent::blank(new_id());
        cy.name = "Cy".into();
        cy.model = app.current().unwrap().model.clone();
        app.roster.list.push(cy);
        let hand = |id: &str, background: bool| Step {
            id: id.into(),
            kind: "tool".into(),
            tool: Some(crate::tools::DELEGATE.into()),
            args: json!({"agent": "cy", "task": format!("Do {id}"), "background": background})
                .as_object()
                .cloned(),
            bind: Some(id.into()),
            ..Step::default()
        };

        // Waiting is the default: its answer is the step's result.
        save_workflow(&mut app, vec![hand("now", false)], json!({}));
        app.go(Route::Workflows);
        app.run_open_workflow();
        let run = &app.wf_runs[0];
        assert_eq!(run.status, RunStatus::Succeeded, "{}", run.error);
        assert!(run.output.contains("Cy answers"), "{}", run.output);
        assert!(seen.try_recv().unwrap().contains("do now"));

        // Not waiting: the step ends at once saying so, and the agent still gets the task.
        let w = save_workflow(&mut app, vec![hand("later", true)], json!({}));
        app.select_workflow(&w.id);
        app.run_open_workflow();
        let run = &app.wf_runs[0];
        assert_eq!(run.status, RunStatus::Succeeded, "{}", run.error);
        assert!(run.output.contains("not waiting"), "{}", run.output);
        // The agent was started: its request comes in.
        let asked = seen
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(asked.contains("do later"), "{asked}");
    }

    #[cfg(unix)]
    #[test]
    fn a_script_waits_for_your_answer_across_a_restart_and_goes_on_without_redoing_its_calls() {
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(&db, vec![]);
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        let w = Saved {
            id: new_id(),
            name: "Ask first".into(),
            goal: String::new(),
            definition: Definition {
                script: "let a = shell(#{ command: \"echo report\" });\nask(`Send ${a.stdout.trimmed()}?`);\nshell(#{ command: \"echo sent\" }).stdout.trimmed()".into(),
                ..Definition::default()
            },
            created_at: now(),
            published: None,
        }
        .published_as_is();
        app.save("w", |db| db.insert_workflow(&w));
        let me = app.current().unwrap().id.clone();
        app.list_workflow(&me, &w.id, true);
        app.workflows.push(w.clone());
        app.go(Route::Workflows);
        app.select_workflow(&w.id);
        app.run_open_workflow();
        let run = app.wf_runs[0].clone();
        assert_eq!(run.status, RunStatus::Waiting, "{}", run.error);
        let pause = run.pause.clone().unwrap();
        assert_eq!(
            (pause.step.as_str(), pause.prompt.as_str()),
            ("line 2", "Send report?")
        );

        let mut later = db.open();
        later.set_model(app.current().unwrap().model.clone());
        later.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        later.load_workflows();
        later.go(Route::Workflows);
        later.select_workflow(&w.id);
        assert_eq!(later.wf_runs[0].status, RunStatus::Waiting);
        later.answer_wait(&w.id, &run.id, Decision::Go, true);
        let done = &later.wf_runs[0];
        assert_eq!(
            done.status,
            RunStatus::Succeeded,
            "{} {:?}",
            done.error,
            later.wf_notice
        );
        assert_eq!(done.output, "sent");
        assert_eq!(done.steps.len(), 3, "{:?}", done.steps);
    }

    #[test]
    fn a_script_drives_the_browser_through_the_connector() {
        let db = TempDb::new();
        let (app, _seen) = app_with_server(&db, vec![]);
        let def = Definition {
            script: "try { browser(#{ action: \"read\" }); } catch {}".into(),
            ..Definition::default()
        };
        let me = app.current().unwrap().id.clone();
        let prep = app.prepare_flow(&me, None, &def).unwrap();
        assert!(prep.browser.is_some());
        let (outcome, ..) = work(
            &def,
            Go::Fresh(json!({})),
            &prep,
            &Arc::new(AtomicBool::new(false)),
            None,
        );
        // No extension is listening in a test: the connector itself says so.
        let said = outcome.steps[0].error.clone().unwrap_or_default();
        assert!(
            said.contains("no browser is connected"),
            "{:?}",
            outcome.steps
        );
        assert_eq!(outcome.steps[0].kind, "tool", "{:?}", outcome.steps);
    }

    #[cfg(unix)]
    #[test]
    fn a_run_waits_for_your_answer_across_a_restart_and_goes_on_from_the_wait_when_you_give_it() {
        let wait = |id: &str| Step {
            id: id.into(),
            kind: "wait".into(),
            approve: Some("Send {{shown.stdout}}?".into()),
            ..Step::default()
        };
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(&db, vec![]);
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        let w = save_workflow(
            &mut app,
            vec![
                tool_step("show", "echo report", "shown"),
                wait("ok"),
                tool_step("send", "echo sent", "sent"),
            ],
            json!({}),
        );
        app.go(Route::Workflows);
        app.run_open_workflow();
        let run = app.wf_runs[0].clone();
        assert_eq!(run.status, RunStatus::Waiting, "{}", run.error);
        assert!(app.wf_jobs.is_empty(), "nothing is running while it waits");
        let pause = run.pause.clone().unwrap();
        assert_eq!((pause.step.as_str(), pause.until), ("ok", None));
        assert!(
            pause.prompt.starts_with("Send ") && pause.prompt.contains("report"),
            "{}",
            pause.prompt
        );
        assert_eq!(run.steps.len(), 2, "the step after the wait has not run");

        // The app is closed and opened again: the run is still waiting, not failed.
        let mut later = db.open();
        later.set_model(app.current().unwrap().model.clone());
        later.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        later.load_workflows();
        later.go(Route::Workflows);
        later.select_workflow(&w.id);
        assert_eq!(later.wf_runs[0].status, RunStatus::Waiting);
        assert_eq!(later.wf_runs[0].pause, Some(pause));

        // Answered: it goes on from there, once, and is done.
        later.answer_wait(&w.id, &run.id, Decision::Go, true);
        let done = &later.wf_runs[0];
        assert_eq!(
            done.status,
            RunStatus::Succeeded,
            "{} {:?}",
            done.error,
            later.wf_notice
        );
        assert_eq!(done.steps.len(), 3);
        assert!(done.steps[2].output.contains("sent"), "{:?}", done.steps[2]);
        assert!(done.pause.is_none() && done.finished_at.is_some());
        assert_eq!(
            later
                .store
                .as_ref()
                .unwrap()
                .workflow_wait(&run.id)
                .unwrap(),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn declining_a_wait_fails_that_step_and_a_long_delay_goes_on_by_itself_when_it_is_over() {
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(&db, vec![]);
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        let ask = Step {
            id: "ok".into(),
            kind: "wait".into(),
            approve: Some("Sure?".into()),
            ..Step::default()
        };
        let w = save_workflow(
            &mut app,
            vec![ask, tool_step("after", "echo after", "a")],
            json!({}),
        );
        app.go(Route::Workflows);
        app.run_open_workflow();
        let id = app.wf_runs[0].id.clone();
        app.answer_wait(&w.id, &id, Decision::Declined, true);
        let run = &app.wf_runs[0];
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(
            (run.failed_step.as_str(), run.error.contains("declined")),
            ("ok", true)
        );
        assert_eq!(run.steps.len(), 1, "the step after never ran");

        // A delay of ten minutes: not yet, then by itself once the time has passed.
        let nap = Step {
            id: "nap".into(),
            kind: "wait".into(),
            seconds: Some(600),
            ..Step::default()
        };
        let w2 = save_workflow(
            &mut app,
            vec![nap, tool_step("then", "echo then", "t")],
            json!({}),
        );
        app.go(Route::Workflows);
        app.select_workflow(&w2.id);
        app.run_open_workflow();
        assert_eq!(app.wf_runs[0].status, RunStatus::Waiting);
        let until = app.wf_runs[0].pause.as_ref().unwrap().until.unwrap();
        app.resume_due(until - 1);
        assert_eq!(app.wf_runs[0].status, RunStatus::Waiting, "not yet");
        app.resume_due(until);
        assert_eq!(
            app.wf_runs[0].status,
            RunStatus::Succeeded,
            "{}",
            app.wf_runs[0].error
        );
        assert_eq!(app.wf_runs[0].steps.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn the_example_workflows_that_need_no_model_run() {
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(&db, vec![]);
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        app.go(Route::Workflows);
        add_examples(&mut app);
        let total = crate::workflow::examples::all().len();
        assert_eq!(app.workflows.len(), total);
        // They are still there after a restart, and the agent still lists them.
        let mut later = db.open();
        later.load_workflows();
        assert_eq!(later.workflows.len(), total);
        let agent = app.roster.current().unwrap().id.clone();
        assert_eq!(later.workflows_for(&agent).len(), total);

        let run = |app: &mut App, name: &str| {
            let id = app
                .workflows
                .iter()
                .find(|w| w.name == name)
                .unwrap()
                .id
                .clone();
            app.select_workflow(&id);
            app.run_open_workflow();
            (id, app.wf_runs[0].clone())
        };
        let (_, greet) = run(&mut app, "Example: greet three");
        assert_eq!(greet.status, RunStatus::Succeeded, "{}", greet.error);
        for who in ["hello Ann", "hello Bo", "hello Cy"] {
            assert!(greet.output.contains(who), "{}", greet.output);
        }
        let began = std::time::Instant::now();
        let (_, at_once) = run(&mut app, "Example: three things at once");
        assert_eq!(at_once.status, RunStatus::Succeeded, "{}", at_once.error);
        assert!(
            at_once.output.contains("first, second, third"),
            "{}",
            at_once.output
        );
        assert!(
            began.elapsed() < std::time::Duration::from_millis(2600),
            "{:?}",
            began.elapsed()
        );
        let (_, retry) = run(&mut app, "Example: retry and recover");
        assert_eq!(retry.status, RunStatus::Succeeded, "{}", retry.error);
        assert!(
            retry.output.starts_with("it worked") || retry.output.starts_with("gave up"),
            "{}",
            retry.output
        );
        let (_, sorted) = run(&mut app, "Example: sort files (dry run)");
        assert_eq!(sorted.status, RunStatus::Succeeded, "{}", sorted.error);

        // It asks before the last step, and goes on when answered.
        let (id, asked) = run(&mut app, "Example: ask before it goes");
        assert_eq!(asked.status, RunStatus::Waiting, "{}", asked.error);
        assert!(
            asked
                .pause
                .as_ref()
                .unwrap()
                .prompt
                .contains("report ready")
        );
        app.answer_wait(&id, &asked.id, Decision::Go, true);
        assert_eq!(
            app.wf_runs[0].status,
            RunStatus::Succeeded,
            "{}",
            app.wf_runs[0].error
        );
        assert!(app.wf_runs[0].output.contains("sent"));
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_step_ends_the_run_and_says_where_and_why_without_asking_the_model() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(&db, vec![]);
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        let after = Step {
            id: "after".into(),
            kind: "generate".into(),
            instruction: Some("never".into()),
            ..Step::default()
        };
        save_workflow(
            &mut app,
            vec![tool_step("boom", "echo oops >&2; exit 3", "b"), after],
            json!({}),
        );
        app.go(Route::Workflows);
        app.run_open_workflow();
        let run = &app.wf_runs[0];
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(run.failed_step, "boom");
        assert!(
            run.error.contains("exit code: 3") && run.error.contains("oops"),
            "{}",
            run.error
        );
        assert_eq!(run.steps.len(), 1, "the next step never ran");
        assert!(seen.try_recv().is_err(), "the model was never asked");
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_can_run_its_saved_workflow_by_name_and_gets_the_result_back() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream("run_workflow", json!({"name": "say it"})),
                ),
                (200, EVENTS, text_stream("Done.")),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![
            crate::tools::RUN_WORKFLOW.into(),
            crate::tools::SHELL.into(),
        ];
        let w = save_workflow(
            &mut app,
            vec![tool_step("s", "echo ok-from-flow", "r")],
            json!({}),
        );
        app.composer.edit = TextEdit::new("do the thing");
        app.send();
        assert!(seen.recv().unwrap().contains("run_workflow"));
        let second = seen.recv().unwrap();
        assert!(
            second.contains("succeeded") && second.contains("ok-from-flow"),
            "{second}"
        );
        assert!(app.commands.is_empty() && !app.busy());
        assert!(
            matches!(app.current().unwrap().chat().messages.last(), Some(Message::Assistant { text, .. }) if text == "Done.")
        );
        let runs = app
            .store
            .as_ref()
            .unwrap()
            .list_workflow_runs(&w.id, 10)
            .unwrap();
        assert_eq!((runs.len(), runs[0].started_by.as_str()), (1, "agent"));
    }

    #[cfg(unix)]
    #[test]
    fn a_workflow_or_script_using_a_tool_the_agent_approves_waits_once_then_its_steps_run() {
        use crate::guard::{Approvals, SendTo, TripState};
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream("run_workflow", json!({"name": "say it"})),
                ),
                (200, EVENTS, text_stream("Done.")),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![
            crate::tools::RUN_WORKFLOW.into(),
            crate::tools::SHELL.into(),
        ];
        app.roster.current_mut().unwrap().approvals = Approvals {
            on: true,
            to: SendTo::Desktop,
            tools: vec![crate::tools::SHELL.into()],
        };
        save_workflow(
            &mut app,
            vec![tool_step("s", "echo ok-from-flow", "r")],
            json!({}),
        );
        let me = app.current().unwrap().id.clone();
        let script = json!({"steps": [{"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "ls"}}]}).to_string();
        let quiet = json!({"steps": [{"id": "a", "kind": "code", "script": "1 + 1"}]}).to_string();
        let asking = [crate::tools::SHELL.to_owned()];
        assert!(
            app.steps_held(&me, crate::tools::SCRIPT, &script, &asking)
                .is_some()
        );
        assert!(
            app.steps_held(&me, crate::tools::SCRIPT, &quiet, &asking)
                .is_none()
        );
        assert!(
            app.steps_held(&me, crate::tools::SCRIPT, &script, &[])
                .is_none()
        );

        app.composer.edit = TextEdit::new("do the thing");
        app.send();
        assert!(seen.recv().unwrap().contains("run_workflow"));
        let held = match app.current().unwrap().chat().messages.last() {
            Some(Message::Assistant { tools, .. }) => tools[0].clone(),
            other => panic!("no call: {other:?}"),
        };
        let trip = held.trip.clone().unwrap();
        assert_eq!(
            (trip.rule.as_str(), trip.state),
            ("agent.ask", TripState::Asking)
        );
        assert!(trip.why.contains("Run commands"), "{}", trip.why);
        assert!(app.commands.is_empty(), "it has not started");

        let sid = app.current().unwrap().chat().id.clone();
        app.decide_trip(&sid, &held.id, true);
        let second = seen.recv().unwrap();
        assert!(
            second.contains("succeeded") && second.contains("ok-from-flow"),
            "its shell step ran without asking again: {second}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_runs_a_workflow_once_its_settings_add_it_beside_another_agent() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream("run_workflow", json!({"name": "say it"})),
                ),
                (200, EVENTS, text_stream("Done.")),
            ],
        );
        let me = app.current().unwrap().id.clone();
        let other = app
            .roster
            .list
            .iter()
            .find(|a| a.id != me)
            .unwrap()
            .id
            .clone();
        let w = save_workflow(
            &mut app,
            vec![tool_step("s", "echo ok-shared", "r")],
            json!({}),
        );
        // Another agent's at first; then this one lists it too.
        app.list_workflow(&me, &w.id, false);
        app.list_workflow(&other, &w.id, true);
        let agent = app.roster.current_mut().unwrap();
        agent.tools = vec![
            crate::tools::RUN_WORKFLOW.into(),
            crate::tools::SHELL.into(),
        ];
        agent.workflows = vec![w.id.clone()];
        app.composer.edit = TextEdit::new("do the thing");
        app.send();
        assert!(seen.recv().unwrap().contains("say it"), "told about it");
        let second = seen.recv().unwrap();
        assert!(
            second.contains("succeeded") && second.contains("ok-shared"),
            "{second}"
        );
        let runners: Vec<&str> = app
            .roster
            .runners_of(&w.id)
            .into_iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(
            runners,
            vec![me.as_str(), other.as_str()],
            "both may run it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_script_runs_its_steps_on_its_own_and_only_the_last_value_reaches_the_agent() {
        let db = TempDb::new();
        let steps = json!([
            {"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "printf 'noi''se-one\\nkeep-two\\nnoi''se-three'"}, "bind": "out"},
            {"id": "b", "kind": "code", "script": "out.stdout.split(\"\\n\").filter(|l| l.starts_with(\"keep\"))"}
        ]);
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream("script", json!({ "steps": steps })),
                ),
                (200, EVENTS, text_stream("Done.")),
            ],
        );
        app.composer.edit = TextEdit::new("filter it");
        app.send();
        assert!(
            seen.recv().unwrap().contains("\"script\""),
            "offered to every agent"
        );
        let second = seen.recv().unwrap();
        assert!(second.contains("keep-two"), "{second}");
        assert!(
            !second.contains("noise-one") && !second.contains("noise-three"),
            "what the steps read stays out of the chat: {second}"
        );
        assert!(app.commands.is_empty() && !app.busy());
    }

    #[cfg(unix)]
    #[test]
    fn a_script_may_be_rhai_code_checked_before_it_runs() {
        let db = TempDb::new();
        let code = "let out = shell(#{ command: \"printf 'noi''se\\nkeep-two'\" });\nout.stdout.split(\"\\n\").filter(|l| l.starts_with(\"keep\"))";
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, EVENTS, call_stream("script", json!({ "code": code }))),
                (200, EVENTS, text_stream("Done.")),
            ],
        );
        app.composer.edit = TextEdit::new("filter it");
        app.send();
        let _ = seen
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a request");
        let second = seen
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a request");
        assert!(
            second.contains("keep-two") && !second.contains("noise"),
            "{second}"
        );
        // Code the check finds wrong is refused before anything runs, saying what is wrong.
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream("script", json!({ "code": "shell(#{ comand: \"ls\" })" })),
                ),
                (200, EVENTS, text_stream("Sorry.")),
            ],
        );
        app.composer.edit = TextEdit::new("go");
        app.send();
        let _ = seen
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a request");
        let told = seen
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a request");
        assert!(
            told.contains("nothing ran") && told.contains("comand"),
            "{told}"
        );
        assert_eq!(
            parse_script(&json!({"code": "ask(\"ok?\")"}).to_string()).unwrap_err(),
            "a script cannot use ask: it runs at once, with nobody to answer."
        );
    }

    #[test]
    fn a_script_that_cannot_run_is_refused_in_words_the_agent_can_act_on() {
        for (steps, said) in [
            (json!([]), "empty"),
            (
                json!([{"id": "w", "kind": "wait", "seconds": 5}]),
                "cannot use a wait step",
            ),
            (
                json!([{"id": "t", "kind": "tool", "tool": "no_such_tool", "args": {}}]),
                "not a tool a workflow can use",
            ),
            (
                json!([{"id": "t", "kind": "tool", "tool": "typesafe_yes_no", "args": {"content": "x", "question": "q"}}]),
                "neither typesafe nor a system one server is connected",
            ),
        ] {
            let db = TempDb::new();
            let (mut app, seen) = app_with_server(
                &db,
                vec![
                    (
                        200,
                        EVENTS,
                        call_stream("script", json!({ "steps": steps })),
                    ),
                    (200, EVENTS, text_stream("Sorry.")),
                ],
            );
            app.composer.edit = TextEdit::new("go");
            app.send();
            let _ = seen.recv().unwrap();
            let second = seen.recv().unwrap();
            assert!(second.contains(said), "{said}: {second}");
            assert!(app.commands.is_empty());
        }
    }

    #[test]
    fn asking_for_a_workflow_that_does_not_exist_lists_the_ones_there_are() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream("run_workflow", json!({"name": "nope"})),
                ),
                (200, EVENTS, text_stream("Sorry.")),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![crate::tools::RUN_WORKFLOW.into()];
        save_workflow(&mut app, vec![tool_step("s", "echo x", "r")], json!({}));
        app.composer.edit = TextEdit::new("go");
        app.send();
        let _ = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        assert!(
            second.contains("no workflow called") && second.contains("say it"),
            "{second}"
        );
    }

    #[test]
    fn a_typesafe_call_without_typesafe_connected_is_refused_in_words() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream(
                        crate::typesafe::YES_NO,
                        json!({"content": "hi", "question": "Is it spam?"}),
                    ),
                ),
                (200, EVENTS, text_stream("Ok.")),
            ],
        );
        assert!(!app.typesafe_connected());
        app.composer.edit = TextEdit::new("check it");
        app.send();
        let _ = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        assert!(
            second.contains("neither typesafe nor a system one server is connected"),
            "{second}"
        );
        assert!(app.commands.is_empty() && !app.busy());
    }

    #[cfg(unix)]
    #[test]
    fn the_test_everything_example_runs_every_step_to_the_end() {
        let db = TempDb::new();
        // The model is asked twice: to decide (it answers with one of the options) and to write.
        let (mut app, _seen) = app_with_server(
            &db,
            vec![
                (200, EVENTS, text_stream("yes")),
                (200, EVENTS, text_stream("The test workflow ran.")),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        add_examples(&mut app);
        let id = app
            .workflows
            .iter()
            .find(|w| w.name == "Example: test everything")
            .map(|w| w.id.clone())
            .expect("the example was added");
        app.publish_workflow(&id).unwrap();
        // The workflow it runs has to be live too.
        let greet = app
            .workflows
            .iter()
            .find(|w| w.name == "Example: greet")
            .map(|w| w.id.clone())
            .unwrap();
        app.publish_workflow(&greet).unwrap();
        app.publish_workflow(&id).unwrap();
        app.select_workflow(&id);
        app.run_open_workflow();
        let run = &app.wf_runs[0];
        assert_eq!(
            run.status,
            RunStatus::Succeeded,
            "{} at {}",
            run.error,
            run.failed_step
        );
        let ran: std::collections::BTreeSet<&str> =
            run.steps.iter().map(|l| l.kind.as_str()).collect();
        for kind in [
            "tool", "set", "code", "if", "switch", "for_each", "while", "parallel", "try", "flow",
            "wait", "decide", "generate",
        ] {
            assert!(ran.contains(kind), "no {kind} step ran: {ran:?}");
        }
        assert_eq!(run.output, "The test workflow ran.");
    }
}
