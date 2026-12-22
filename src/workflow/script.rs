//! Script workflows: a workflow written as Rhai code (see `docs/script-builder.md`). Tools are
//! functions taking a map, `shell(#{ command: "ls" })`, `mcp::github::list_issues(#{ .. })`, and
//! go through [`Env::tool`] like a step's, so the guardrails see every call. The model is reached
//! through `generate` and `decide`, other workflows through `run_flow`.
//!
//! Rhai's functions must own what they hold and [`Env`] borrows, so the script runs on a thread of
//! its own and each call is a request down a channel to the run's thread, which makes the call,
//! logs it and answers.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use rhai::{Dynamic, Engine, EvalAltResult, Module, NativeCallContext, Position};
use serde_json::{Map, Value, json};

use super::definition::{Definition, Field, STEP_TOOLS};
use super::engine::{self, Ending, Env, Outcome, StepLog, Usage};
use super::pause::{Decision, Entry, Journal, Snapshot};
use super::template::as_text;
use crate::runs::clip;

/// Rhai operations one run may take. Time spent inside tools is not counted.
pub const MAX_OPERATIONS: u64 = 10_000_000;
/// Tool, model and workflow calls one run may make.
pub const MAX_CALLS: usize = 500;
/// The root of MCP calls: `mcp::server::tool(#{..})`.
pub(super) const MCP: &str = "mcp";
/// Reaches a tool by its exact name, for one Rhai cannot spell.
pub(super) const TOOL: &str = "tool";
pub(super) const GENERATE: &str = "generate";
pub(super) const DECIDE: &str = "decide";
pub(super) const RUN_FLOW: &str = "run_flow";
pub(super) const ASK: &str = "ask";
pub(super) const WAIT: &str = "wait";
const PAUSED: &str = "paused";
const CHANGED: &str = "The workflow was changed while this waited, so it cannot go on.";
/// How much of a call's result its log line keeps.
const LOG_OUTPUT: usize = 4000;
const STOPPED: &str = "stopped";

/// The tools a script calls by their plain name.
pub(super) fn plain_tools() -> impl Iterator<Item = &'static str> {
    STEP_TOOLS.into_iter().chain([
        crate::tools::DELEGATE,
        crate::connector::NAME,
        crate::typesafe::YES_NO,
        crate::typesafe::CHOOSE,
        crate::typesafe::SCORE,
        crate::typesafe::LOCATE,
    ])
}

/// What a new script starts with: one of each kind of call, to change or delete.
pub const STARTER: &str = r#"// A script workflow, in Rhai. Tools take a map of arguments.
// Its last value is what the run gives back.

let files = shell(#{ command: "ls" });
let lines = files.stdout.lines();

// The model writes text, or picks one of fixed options:
// let summary = generate("Summarise these file names", lines);
// or answers with checked fields (a list is a choice, a ? makes one optional):
// let r = generate("Rate them", lines, #{ score: "number", level: ["low", "high"], why: "text?" });

`${lines.len()} files`
"#;

/// What a script asks the run to do.
enum Call {
    Tool(String),
    Generate {
        instruction: String,
        data: Value,
        /// The fields to answer with; none for text.
        reply: Vec<Field>,
    },
    Decide {
        question: String,
        options: Vec<String>,
        input: Value,
    },
    Flow {
        name: String,
        inputs: Map<String, Value>,
    },
    /// Waits for you to approve `prompt`.
    Ask(String),
    /// Waits this many seconds; a long wait pauses the run.
    Wait(i64),
}

impl Call {
    /// What the call is, to tell a replayed call is the one recorded.
    fn ident(&self) -> String {
        match self {
            Call::Tool(name) => format!("tool {name}"),
            Call::Generate { .. } => GENERATE.to_owned(),
            Call::Decide { .. } => DECIDE.to_owned(),
            Call::Flow { name, .. } => format!("flow {name}"),
            Call::Ask(_) => ASK.to_owned(),
            Call::Wait(_) => WAIT.to_owned(),
        }
    }

    /// What it was given, to tell a replayed call is the one recorded.
    fn given(&self, args: &Value) -> Value {
        match self {
            Call::Tool(_) => args.clone(),
            // Without fields, what a run made before replies existed still matches.
            Call::Generate {
                instruction,
                data,
                reply,
            } if reply.is_empty() => json!([instruction, data]),
            Call::Generate {
                instruction,
                data,
                reply,
            } => json!([instruction, data, reply]),
            Call::Decide {
                question,
                options,
                input,
            } => json!([question, options, input]),
            Call::Flow { name, inputs } => json!([name, inputs]),
            Call::Ask(prompt) => json!(prompt),
            Call::Wait(n) => json!(n),
        }
    }

    /// Whether it pauses the run until it is answered.
    fn pauses(&self) -> bool {
        match self {
            Call::Ask(_) => true,
            Call::Wait(n) => *n > i64::from(super::definition::INLINE_WAIT),
            _ => false,
        }
    }
}

struct Request {
    call: Call,
    args: Value,
    line: usize,
    reply: mpsc::SyncSender<Result<Value, String>>,
}

/// The engine that parses scripts: nothing folded, so map literals stay as written for the check.
/// Not strict about names, which would refuse `inputs` and the `mcp` module: an unknown name
/// fails where it is used.
pub(super) static PARSER: LazyLock<Engine> = LazyLock::new(|| {
    let mut e = super::expr::base();
    e.set_optimization_level(rhai::OptimizationLevel::None);
    e.set_strict_variables(false);
    e
});

/// Why `src` cannot be read as a script, if it cannot, with the line.
pub fn parse_problems(src: &str) -> Vec<String> {
    match PARSER.compile(src) {
        Ok(_) => Vec::new(),
        Err(e) => vec![format!("{}: {}", at(e.position()), e.err_type())],
    }
}

fn at(pos: Position) -> String {
    match pos.line() {
        Some(line) => format!("line {line}"),
        None => "the script".to_owned(),
    }
}

/// The real name of the tool a call names, if it names one: `shell` is `shell`,
/// `mcp::github::list` is `mcp__github__list`.
pub(super) fn tool_of(call: &rhai::FnCallExpr) -> Option<String> {
    let path: Vec<&str> = call
        .namespace
        .path
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    match path.as_slice() {
        [] => plain_tools()
            .find(|t| *t == call.name.as_str())
            .map(str::to_owned),
        [MCP, server] => Some(format!("{}{server}__{}", crate::mcp::PREFIX, call.name)),
        _ => None,
    }
}

/// What a script calls, as far as its code says: the tools, the workflows `run_flow` names and
/// the team members `delegate` hands to, each once, so a run can have them ready. Names that are
/// not written out cannot be known here; [`super::script_check::check`] asks for them to be.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Uses {
    pub tools: Vec<String>,
    pub flows: Vec<String>,
    pub agents: Vec<String>,
}

pub fn uses(src: &str) -> Uses {
    let mut got = Uses::default();
    let Ok(ast) = PARSER.compile(src) else {
        return got;
    };
    let add = |list: &mut Vec<String>, name: String| {
        if !list.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
            list.push(name);
        }
    };
    ast.walk(&mut |path: &[rhai::ASTNode]| {
        let Some(rhai::ASTNode::Expr(rhai::Expr::FnCall(call, _))) = path.last() else {
            return true;
        };
        let first_text = match call.args.first() {
            Some(rhai::Expr::StringConstant(t, _)) => Some(t.trim().to_owned()),
            _ => None,
        };
        if let Some(tool) = tool_of(call) {
            if tool == crate::tools::DELEGATE
                && let Some(who) = arg_text(call, "agent")
            {
                add(&mut got.agents, who);
            }
            add(&mut got.tools, tool);
        } else if call.namespace.path.is_empty() {
            match (call.name.as_str(), first_text) {
                (TOOL, Some(t)) => add(&mut got.tools, t),
                (RUN_FLOW, Some(w)) => add(&mut got.flows, w),
                _ => {}
            }
        }
        true
    });
    got
}

/// Whether `src` calls `ask` anywhere: a script an agent runs at once may not.
pub fn calls_ask(src: &str) -> bool {
    let Ok(ast) = PARSER.compile(src) else {
        return false;
    };
    let mut found = false;
    ast.walk(&mut |path: &[rhai::ASTNode]| {
        if let Some(rhai::ASTNode::Expr(rhai::Expr::FnCall(call, _))) = path.last()
            && call.namespace.path.is_empty()
            && call.name == ASK
        {
            found = true;
        }
        !found
    });
    found
}

/// The fields a script's `reply` map asks for.
fn reply_fields(reply: rhai::Map) -> Result<Vec<Field>, Box<rhai::EvalAltResult>> {
    let given = json_of(&Dynamic::from_map(reply))?;
    let map = given.as_object().cloned().unwrap_or_default();
    super::definition::fields_of_map(&map).map_err(Into::into)
}

/// The text written for `key` in a call's argument map, when it is written out.
pub(super) fn arg_text(call: &rhai::FnCallExpr, key: &str) -> Option<String> {
    let Some(rhai::Expr::Map(map, _)) = call.args.first() else {
        return None;
    };
    map.0
        .iter()
        .find(|(k, _)| k.name == key)
        .and_then(|(_, v)| match v {
            rhai::Expr::StringConstant(t, _) => Some(t.trim().to_owned()),
            _ => None,
        })
}

/// The `mcp` module a script needs: one function for each `mcp::server::tool` it calls.
fn mcp_module(ast: &rhai::AST, tx: &mpsc::Sender<Request>) -> Module {
    let mut servers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    ast.walk(&mut |path: &[rhai::ASTNode]| {
        if let Some(rhai::ASTNode::Expr(rhai::Expr::FnCall(call, _))) = path.last()
            && let [root, server] = call.namespace.path.as_slice()
            && root.name == MCP
        {
            servers
                .entry(server.name.to_string())
                .or_default()
                .insert(call.name.to_string());
        }
        true
    });
    let mut root = Module::new();
    for (server, tools) in servers {
        let mut m = Module::new();
        for t in tools {
            let real = format!("{}{server}__{t}", crate::mcp::PREFIX);
            let tx = tx.clone();
            m.set_native_fn(
                t.as_str(),
                move |ctx: NativeCallContext, args: rhai::Map| {
                    ask(&tx, &ctx, Call::Tool(real.clone()), args)
                },
            );
        }
        root.set_sub_module(server, m);
    }
    root
}

/// Sends `call` to the run and waits for its answer, as a Rhai value or a Rhai error.
fn ask(
    tx: &mpsc::Sender<Request>,
    ctx: &NativeCallContext,
    call: Call,
    args: rhai::Map,
) -> Result<Dynamic, Box<EvalAltResult>> {
    let args: Value = rhai::serde::from_dynamic(&Dynamic::from_map(args))?;
    let (reply, answer) = mpsc::sync_channel(1);
    let line = ctx.call_position().line().unwrap_or(0);
    tx.send(Request {
        call,
        args,
        line,
        reply,
    })
    .map_err(|_| STOPPED.to_owned())?;
    match answer.recv().map_err(|_| STOPPED.to_owned())? {
        Ok(v) => rhai::serde::to_dynamic(v),
        Err(why) => Err(why.into()),
    }
}

fn text_of(v: Dynamic) -> String {
    v.into_string().unwrap_or_else(|v| v.to_string())
}

/// `text` for a shell command: outside quotes a plain word as it is, anything else in single
/// quotes; inside `'…'` or `"…"` escaped for them.
fn shell_quoted(text: &str, inside: Option<char>) -> String {
    match inside {
        Some('\'') => text.replace('\'', "'\\''"),
        Some('"') => text
            .chars()
            .flat_map(|c| {
                let esc = matches!(c, '\\' | '"' | '$' | '`').then_some('\\');
                esc.into_iter().chain(std::iter::once(c))
            })
            .collect(),
        _ if !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_./:@%+=,-".contains(c)) =>
        {
            text.to_owned()
        }
        _ => format!("'{}'", text.replace('\'', "'\\''")),
    }
}

fn json_of(v: &Dynamic) -> Result<Value, Box<EvalAltResult>> {
    rhai::serde::from_dynamic(v)
}

/// The engine a run uses: the shared limits and helpers, a higher operation budget, Stop, and
/// every function that reaches out sending its request down `tx`.
fn engine_for(
    ast: &rhai::AST,
    tx: mpsc::Sender<Request>,
    env: &Env,
    halted: &Arc<AtomicBool>,
) -> Engine {
    let mut e = super::expr::base();
    e.set_max_operations(MAX_OPERATIONS);
    let stop = Arc::clone(env.cancel);
    // A pause or a changed script ends it at once: Rhai's `catch` cannot hold on to that.
    let halt = Arc::clone(halted);
    e.on_progress(move |_| {
        (stop.load(Ordering::Relaxed) || halt.load(Ordering::Relaxed)).then(|| STOPPED.into())
    });
    // A value put into a shell command, as a step's command quotes it: as one word, or escaped
    // for the quotes it sits in.
    e.register_fn("quoted", |v: Dynamic| -> String {
        shell_quoted(&text_of(v), None)
    });
    e.register_fn("quoted", |v: Dynamic, inside: &str| -> String {
        shell_quoted(&text_of(v), inside.chars().next())
    });
    let t = tx.clone();
    e.register_fn(ASK, move |ctx: NativeCallContext, prompt: &str| {
        ask(&t, &ctx, Call::Ask(prompt.to_owned()), rhai::Map::new())
    });
    let t = tx.clone();
    e.register_fn(WAIT, move |ctx: NativeCallContext, seconds: i64| {
        if !(1..=i64::from(super::definition::MAX_WAIT)).contains(&seconds) {
            return Err(format!("wait takes 1 to {} seconds", super::definition::MAX_WAIT).into());
        }
        ask(&t, &ctx, Call::Wait(seconds), rhai::Map::new())
    });
    for name in plain_tools() {
        let tx = tx.clone();
        e.register_fn(name, move |ctx: NativeCallContext, args: rhai::Map| {
            ask(&tx, &ctx, Call::Tool(name.to_owned()), args)
        });
    }
    let t = tx.clone();
    e.register_fn(
        TOOL,
        move |ctx: NativeCallContext, name: &str, args: rhai::Map| {
            ask(&t, &ctx, Call::Tool(name.to_owned()), args)
        },
    );
    let t = tx.clone();
    e.register_fn(
        GENERATE,
        move |ctx: NativeCallContext, instruction: &str| {
            let call = Call::Generate {
                instruction: instruction.to_owned(),
                data: Value::Null,
                reply: Vec::new(),
            };
            ask(&t, &ctx, call, rhai::Map::new())
        },
    );
    let t = tx.clone();
    e.register_fn(
        GENERATE,
        move |ctx: NativeCallContext, instruction: &str, data: Dynamic| {
            let call = Call::Generate {
                instruction: instruction.to_owned(),
                data: json_of(&data)?,
                reply: Vec::new(),
            };
            ask(&t, &ctx, call, rhai::Map::new())
        },
    );
    let t = tx.clone();
    e.register_fn(
        GENERATE,
        move |ctx: NativeCallContext, instruction: &str, data: Dynamic, reply: rhai::Map| {
            let call = Call::Generate {
                instruction: instruction.to_owned(),
                data: json_of(&data)?,
                reply: reply_fields(reply)?,
            };
            ask(&t, &ctx, call, rhai::Map::new())
        },
    );
    let t = tx.clone();
    e.register_fn(
        DECIDE,
        move |ctx: NativeCallContext, question: &str, options: rhai::Array, input: Dynamic| {
            let options = options
                .iter()
                .map(|o| o.to_string())
                .filter(|o| !o.trim().is_empty())
                .collect::<Vec<_>>();
            if options.len() < 2 {
                return Err("decide needs at least two options".into());
            }
            let call = Call::Decide {
                question: question.to_owned(),
                options,
                input: json_of(&input)?,
            };
            ask(&t, &ctx, call, rhai::Map::new())
        },
    );
    let t = tx.clone();
    e.register_fn(RUN_FLOW, move |ctx: NativeCallContext, name: &str| {
        let call = Call::Flow {
            name: name.to_owned(),
            inputs: Map::new(),
        };
        ask(&t, &ctx, call, rhai::Map::new())
    });
    let t = tx.clone();
    e.register_fn(
        RUN_FLOW,
        move |ctx: NativeCallContext, name: &str, inputs: rhai::Map| {
            let given = json_of(&Dynamic::from_map(inputs))?;
            let call = Call::Flow {
                name: name.to_owned(),
                inputs: given.as_object().cloned().unwrap_or_default(),
            };
            ask(&t, &ctx, call, rhai::Map::new())
        },
    );
    e.register_static_module(MCP, mcp_module(ast, &tx).into());
    e
}

/// The run's side: makes each call the script asks for and keeps the log.
struct Dispatch<'a, 'e> {
    env: &'a Env<'e>,
    out: Outcome,
    calls: usize,
    /// Why the run has taken in outside text, once it has. Every tool call after is reviewed.
    outside: Option<&'static str>,
    /// The workflows being run inside one another, outermost first, this one's last.
    flows: Vec<String>,
    /// Every call made, in order, with what it gave: what a pause keeps to replay.
    journal: Vec<Entry>,
    /// A resumed run's calls up to its pause, answered from here instead of being made again.
    replay: VecDeque<Entry>,
    /// What was answered to the call a resumed run paused at.
    decision: Option<Decision>,
    /// The run is pausing at a call: what it asks, until when (a long wait), and its line.
    pause: Option<(String, Option<i64>, usize)>,
    /// What was replayed is not what the script now calls.
    changed: bool,
    /// Ends the script at its next operation, for a pause or a change.
    halted: Arc<AtomicBool>,
    /// The message that started the run, when one did.
    message: Option<Value>,
}

impl Dispatch<'_, '_> {
    fn tell(&self) {
        if let Some(watch) = self.env.progress {
            watch(&self.out.steps);
        }
    }

    fn halt(&self) {
        self.halted.store(true, Ordering::Relaxed);
    }

    fn handle(&mut self, req: &Request) -> Result<Value, String> {
        if self.env.cancel.load(Ordering::Relaxed) || self.pause.is_some() || self.changed {
            return Err(STOPPED.to_owned());
        }
        let (what, given) = (req.call.ident(), req.call.given(&req.args));
        if let Some(e) = self.replay.pop_front() {
            if e.what != what || e.args != given {
                self.changed = true;
                self.halt();
                return Err(CHANGED.to_owned());
            }
            self.calls += 1;
            let answer = match &e.error {
                Some(why) => Err(why.clone()),
                None => Ok(e.value.clone()),
            };
            self.journal.push(e);
            return answer;
        }
        if req.call.pauses() {
            return self.pause_point(req, what, given);
        }
        let result = self.logged(req);
        self.journal.push(Entry {
            what,
            args: given,
            value: result.as_ref().ok().cloned().unwrap_or(Value::Null),
            error: result.as_ref().err().cloned(),
        });
        result
    }

    /// An `ask`, or a wait too long to wait out here: answered when the run goes on, else it
    /// pauses the run here.
    fn pause_point(&mut self, req: &Request, what: String, given: Value) -> Result<Value, String> {
        let (kind, said) = describe(&req.call, &req.args);
        let Some(decision) = self.decision.take() else {
            let (prompt, until) = match &req.call {
                Call::Ask(prompt) => (prompt.clone(), None),
                Call::Wait(n) => (
                    format!(
                        "Wait {}",
                        super::pause::span(u32::try_from(*n).unwrap_or(u32::MAX))
                    ),
                    Some(super::pause::unix_now() + n),
                ),
                _ => unreachable!("only asks and waits pause"),
            };
            self.out.steps.push(StepLog {
                id: format!("line {}", req.line),
                kind: kind.to_owned(),
                what: said,
                output: format!("waiting: {prompt}"),
                error: None,
                ms: 0,
                path: String::new(),
                rounds: Vec::new(),
                running: false,
                pinned: false,
            });
            self.tell();
            self.pause = Some((prompt, until, req.line));
            self.halt();
            return Err(PAUSED.to_owned());
        };
        let result = match (decision, &req.call) {
            (Decision::Declined, Call::Ask(prompt)) => Err(format!("You declined: {prompt}")),
            (Decision::Declined, _) => Err("You declined the wait.".to_owned()),
            (Decision::Go, Call::Wait(n)) => Ok(json!({ "waited": n })),
            (Decision::Go, _) => Ok(Value::Bool(true)),
        };
        if let Some(log) = self.out.steps.last_mut() {
            match &result {
                Ok(v) => log.output = as_text(v),
                Err(e) => log.error = Some(e.clone()),
            }
        }
        self.tell();
        self.journal.push(Entry {
            what,
            args: given,
            value: result.as_ref().ok().cloned().unwrap_or(Value::Null),
            error: result.as_ref().err().cloned(),
        });
        result
    }

    /// Makes a call with a line in the log for it.
    fn logged(&mut self, req: &Request) -> Result<Value, String> {
        self.calls += 1;
        if self.calls > MAX_CALLS {
            return Err(format!("a script may make {MAX_CALLS} calls at most"));
        }
        let (kind, what) = describe(&req.call, &req.args);
        self.out.steps.push(StepLog {
            id: format!("line {}", req.line),
            kind: kind.to_owned(),
            what,
            output: String::new(),
            error: None,
            ms: 0,
            path: String::new(),
            rounds: Vec::new(),
            running: true,
            pinned: false,
        });
        self.tell();
        let began = Instant::now();
        let result = self.make(&req.call, &req.args);
        if let Some(log) = self.out.steps.iter_mut().rev().find(|l| l.running) {
            log.running = false;
            log.ms = began.elapsed().as_millis() as u64;
            match &result {
                Ok(v) => log.output = clip(&as_text(v), LOG_OUTPUT).0,
                Err(e) => log.error = Some(e.clone()),
            }
        }
        self.tell();
        result
    }

    fn make(&mut self, call: &Call, args: &Value) -> Result<Value, String> {
        let env = self.env;
        match call {
            Call::Tool(name) => {
                // An agent asked for fields gets them in its task; `reply` is not the tool's own.
                let mut args = args.clone();
                let given = (name == crate::tools::DELEGATE)
                    .then(|| args.as_object_mut().and_then(|a| a.remove("reply")))
                    .flatten();
                let reply = match given {
                    Some(Value::Object(m)) => {
                        if args.get("background").and_then(Value::as_bool) == Some(true) {
                            return Err("a background agent's answer is never waited for, so it cannot have reply fields".to_owned());
                        }
                        let fields = super::definition::fields_of_map(&m)?;
                        if let Some(Value::String(task)) = args.get("task") {
                            args["task"] = Value::String(engine::task_with_fields(task, &fields));
                        }
                        fields
                    }
                    Some(_) => {
                        return Err("reply is a map of fields: #{ total: \"number\" }".to_owned());
                    }
                    None => Vec::new(),
                };
                let args = &args;
                let done = (env.tool)(name, args, self.outside);
                if self.outside.is_none() {
                    self.outside = done.outside;
                }
                if done.error.is_none() {
                    let seen = super::script_check::Ty::of_json(&done.value);
                    let joined = match self.out.shapes.remove(name) {
                        Some(old) => old.join(seen),
                        None => seen,
                    };
                    self.out.shapes.insert(name.clone(), joined);
                }
                match done.error {
                    Some(why) => Err(why),
                    None if reply.is_empty() => Ok(done.value),
                    None => engine::fields_of_answer(&done.value, &reply, &mut |sys, m| {
                        self.model(sys, m)
                    }),
                }
            }
            Call::Generate {
                instruction,
                data,
                reply,
            } => {
                let mut msg = format!("INSTRUCTION:\n{instruction}");
                if !data.is_null() {
                    msg.push_str(&format!("\n\nDATA:\n{data}"));
                }
                if !reply.is_empty() {
                    return engine::ask_shaped(&msg, reply, &mut |sys, m| self.model(sys, m))
                        .map_err(|why| format!("The model's reply {why}."));
                }
                let text = self.model(engine::GENERATE_SYSTEM, &msg)?;
                match text.trim() {
                    "" => Err("The model wrote nothing.".to_owned()),
                    t => Ok(Value::String(t.to_owned())),
                }
            }
            Call::Decide {
                question,
                options,
                input,
            } => {
                let msg = format!(
                    "QUESTION:\n{question}\n\nOPTIONS:\n{}\n\nINPUT:\n«input»\n\nDATA:\n{}",
                    json!(options),
                    json!({ "input": input })
                );
                let mut asking = msg.clone();
                let mut said = String::new();
                for _ in 0..=engine::RETRIES {
                    let answer = self.model(engine::DECIDE_SYSTEM, &asking)?;
                    if let Some(option) = engine::pick(options, &answer) {
                        return Ok(Value::String(option));
                    }
                    let why = format!("it is none of: {}", options.join(", "));
                    asking = engine::asked_again(&msg, &answer, &why);
                    said = answer;
                }
                Err(format!(
                    "The model answered {:?}, which is none of: {}.",
                    clip(said.trim(), 80).0,
                    options.join(", ")
                ))
            }
            Call::Flow { name, inputs } => self.flow(name, inputs),
            Call::Wait(n) => {
                let until = Instant::now() + std::time::Duration::from_secs(n.unsigned_abs());
                while Instant::now() < until {
                    if env.cancel.load(Ordering::Relaxed) {
                        return Err(STOPPED.to_owned());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Ok(json!({ "waited": n }))
            }
            Call::Ask(_) => unreachable!("an ask is a pause point"),
        }
    }

    fn model(&mut self, system: &str, message: &str) -> Result<String, String> {
        let (text, used) = (self.env.model)(system, message)?;
        self.out.usage.add(used);
        Ok(text)
    }

    fn flow(&mut self, name: &str, given: &Map<String, Value>) -> Result<Value, String> {
        let Some((id, sub)) = (self.env.flow)(name.trim()) else {
            return Err(format!("There is no workflow called {name:?}."));
        };
        if self.flows.contains(&id) {
            return Err(format!("The workflow {name:?} would run itself."));
        }
        if self.flows.len() >= super::definition::MAX_FLOW_DEPTH {
            return Err(format!(
                "Workflows may run inside each other {} deep at most.",
                super::definition::MAX_FLOW_DEPTH
            ));
        }
        let inputs = engine::bind_inputs(&sub, given)?;
        let mut flows = self.flows.clone();
        flows.push(id);
        let (done, value) = run_def(&sub, &inputs, self.env, flows);
        self.out.usage.add(done.usage);
        self.out.shapes.extend(done.shapes);
        if self.outside.is_none() {
            self.outside = done.outside;
        }
        let nested = done.steps.into_iter().map(|mut l| {
            l.path = format!("{name}.{}", l.path);
            l
        });
        self.out.steps.extend(nested);
        match done.ending {
            Ending::Succeeded => Ok(value),
            Ending::Stopped => Err(STOPPED.to_owned()),
            Ending::Failed { step, error } => Err(format!("{name} failed at {step}: {error}")),
            Ending::Waiting { .. } => Err(format!("{name} waits, which a script cannot yet")),
        }
    }
}

/// A call as its log line shows it: its kind and the call in short.
fn describe(call: &Call, args: &Value) -> (&'static str, String) {
    let short = |v: &Value| clip(&v.to_string(), 120).0;
    match call {
        Call::Tool(name) => ("tool", format!("{name} {}", short(args))),
        Call::Generate { instruction, .. } => ("generate", clip(instruction, 120).0),
        Call::Decide { question, .. } => ("decide", clip(question, 120).0),
        Call::Flow { name, .. } => ("flow", format!("ran {name}")),
        Call::Ask(prompt) => ("wait", format!("ask: {}", clip(prompt, 120).0)),
        Call::Wait(n) => ("wait", format!("wait {n} s")),
    }
}

/// Runs a workflow of either kind inside another, `flows` being the ones it is inside and itself.
pub(super) fn run_def(
    def: &Definition,
    inputs: &Value,
    env: &Env,
    flows: Vec<String>,
) -> (Outcome, Value) {
    if def.is_script() {
        run_nested(&def.script, inputs, env, flows)
    } else {
        engine::execute_nested(def, inputs, env, flows)
    }
}

/// Runs the script workflow `def`. `inputs` are what [`engine::bind_inputs`] gave.
pub fn run(def: &Definition, inputs: &Value, env: &Env) -> Outcome {
    run_nested(&def.script, inputs, env, Vec::new()).0
}

/// Runs it as started by a message, which it reads as `message`. Every call after is reviewed
/// when the message is outside text.
pub fn run_with(def: &Definition, inputs: &Value, started: &engine::Started, env: &Env) -> Outcome {
    let mut d = dispatch(env, Vec::new());
    d.outside = started.outside;
    d.message = Some(started.message.clone());
    drive(&def.script, inputs, d).0
}

pub(crate) fn empty() -> Outcome {
    Outcome {
        ending: Ending::Succeeded,
        output: String::new(),
        steps: Vec::new(),
        usage: Usage::default(),
        snapshot: None,
        memos: Vec::new(),
        values: Default::default(),
        outside: None,
        shapes: Default::default(),
    }
}

pub(super) fn run_nested(
    src: &str,
    inputs: &Value,
    env: &Env,
    flows: Vec<String>,
) -> (Outcome, Value) {
    drive(src, inputs, dispatch(env, flows))
}

fn dispatch<'a, 'e>(env: &'a Env<'e>, flows: Vec<String>) -> Dispatch<'a, 'e> {
    Dispatch {
        env,
        out: empty(),
        calls: 0,
        outside: None,
        flows,
        journal: Vec::new(),
        replay: VecDeque::new(),
        decision: None,
        pause: None,
        changed: false,
        halted: Arc::default(),
        message: None,
    }
}

/// Goes on with a script that paused, once `decision` answers the call it paused at: it runs
/// again from the top, its calls up to the pause answered from the snapshot's journal.
pub fn resume(def: &Definition, snapshot: Snapshot, decision: Decision, env: &Env) -> Outcome {
    let mut d = dispatch(env, Vec::new());
    let Some(journal) = snapshot.journal else {
        d.out.ending = Ending::Failed {
            step: String::new(),
            error: CHANGED.to_owned(),
        };
        return d.out;
    };
    d.out.steps = snapshot.steps;
    d.out.usage = snapshot.usage;
    d.outside = snapshot
        .tainted
        .first()
        .map(|(_, why)| super::pause::intern(why));
    d.replay = journal.calls.into();
    d.message = journal.message;
    d.decision = Some(decision);
    drive(&def.script, &journal.inputs, d).0
}

fn drive(src: &str, inputs: &Value, mut d: Dispatch) -> (Outcome, Value) {
    let env = d.env;
    let ast = match PARSER.compile(src) {
        Ok(ast) => ast,
        Err(e) => {
            d.out.ending = Ending::Failed {
                step: at(e.position()),
                error: e.err_type().to_string(),
            };
            return (d.out, Value::Null);
        }
    };
    let (tx, rx) = mpsc::channel::<Request>();
    let engine = engine_for(&ast, tx, env, &d.halted);
    let given = rhai::serde::to_dynamic(inputs).unwrap_or(Dynamic::UNIT);
    let message = d
        .message
        .as_ref()
        .map(|m| rhai::serde::to_dynamic(m).unwrap_or(Dynamic::UNIT));
    let result = std::thread::scope(|s| {
        let worker = s.spawn(move || {
            let mut scope = rhai::Scope::new();
            scope.push_constant_dynamic("inputs", given);
            if let Some(m) = message {
                scope.push_constant_dynamic(super::definition::MESSAGE, m);
            }
            let got = engine.eval_ast_with_scope::<Dynamic>(&mut scope, &ast);
            drop(engine);
            got
        });
        for req in rx {
            let answer = d.handle(&req);
            let _ = req.reply.send(answer);
        }
        worker.join()
    });
    d.out.outside = d.outside;
    if let Some((prompt, until, line)) = d.pause.take() {
        d.out.snapshot = Some(Snapshot {
            frames: Vec::new(),
            taken: d.calls,
            tainted: d
                .outside
                .map(|why| vec![("script".to_owned(), why.to_owned())])
                .unwrap_or_default(),
            steered: None,
            output: String::new(),
            steps: d.out.steps.clone(),
            usage: d.out.usage,
            journal: Some(Journal {
                inputs: inputs.clone(),
                calls: std::mem::take(&mut d.journal),
                message: d.message.clone(),
            }),
        });
        d.out.ending = Ending::Waiting {
            step: format!("line {line}"),
            prompt,
            until,
        };
        return (d.out, Value::Null);
    }
    // A resumed script that ends before it reaches its pause is not the one that paused.
    if d.changed || !d.replay.is_empty() {
        d.out.ending = Ending::Failed {
            step: String::new(),
            error: CHANGED.to_owned(),
        };
        return (d.out, Value::Null);
    }
    let value = match result {
        Err(_) => Err(("the script".to_owned(), "the script crashed".to_owned())),
        Ok(Err(e)) => Err((at(e.position()), failure(&e))),
        Ok(Ok(v)) => json_of(&v).map_err(|_| {
            (
                "the end".to_owned(),
                "the script's last value is not something a workflow can keep".to_owned(),
            )
        }),
    };
    match value {
        Ok(v) => {
            d.out.output = as_text(&v);
            (d.out, v)
        }
        Err(_) if env.cancel.load(Ordering::Relaxed) => {
            d.out.ending = Ending::Stopped;
            (d.out, Value::Null)
        }
        Err((step, error)) => {
            d.out.ending = Ending::Failed { step, error };
            (d.out, Value::Null)
        }
    }
}

/// What went wrong, without Rhai's wrapping of an error thrown inside a function it called.
fn failure(e: &EvalAltResult) -> String {
    match e {
        EvalAltResult::ErrorInFunctionCall(_, _, inner, _) => failure(inner),
        EvalAltResult::ErrorRuntime(v, _) => v.to_string(),
        EvalAltResult::ErrorTooManyOperations(_) => {
            format!("the script ran more than {MAX_OPERATIONS} operations")
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::engine::ToolOutcome;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    fn script(src: &str) -> Definition {
        Definition {
            script: src.to_owned(),
            ..Definition::default()
        }
    }

    /// Runs `src` with a fake shell that echoes its command, recording each tool call.
    fn go(src: &str, inputs: Value) -> (Outcome, Vec<(String, Value, bool)>) {
        let seen = Mutex::new(Vec::new());
        let tool = |name: &str, args: &Value, outside: Option<&str>| {
            seen.lock()
                .unwrap()
                .push((name.to_owned(), args.clone(), outside.is_some()));
            match name {
                "shell" => ToolOutcome {
                    value: json!({"exit_code": 0, "stdout": args["command"], "stderr": ""}),
                    ..ToolOutcome::default()
                },
                "web_fetch" => ToolOutcome {
                    value: json!("page"),
                    outside: Some("a web page"),
                    ..ToolOutcome::default()
                },
                "mcp__gh__list_issues" => ToolOutcome {
                    value: json!([{"title": "a"}, {"title": "b"}]),
                    ..ToolOutcome::default()
                },
                "delegate" => ToolOutcome {
                    value: json!("Counted them. {\"total\": 5}"),
                    ..ToolOutcome::default()
                },
                _ => ToolOutcome {
                    error: Some(format!("no tool {name}")),
                    ..ToolOutcome::default()
                },
            }
        };
        let model = |_: &str, msg: &str| -> engine::Answer {
            let reply = if msg.starts_with("QUESTION") {
                "yes"
            } else if msg.contains("REPLY FIELDS") {
                "{\"score\": 7, \"level\": \"HIGH\"}"
            } else {
                "written"
            };
            Ok((
                reply.to_owned(),
                Usage {
                    calls: 1,
                    ..Usage::default()
                },
            ))
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let flow = |name: &str| {
            (name == "double").then(|| {
                let d: Definition = serde_json::from_value(json!({
                    "inputs": {"n": {"type": "number"}},
                    "script": "inputs.n * 2"
                }))
                .unwrap();
                ("w-double".to_owned(), d)
            })
        };
        let env = Env {
            tool: &tool,
            model: &model,
            cancel: &cancel,
            flow: &flow,
            progress: None,
        };
        let out = run(&script(src), &inputs, &env);
        (out, seen.into_inner().unwrap())
    }

    #[test]
    fn a_script_started_by_a_message_reads_it() {
        let def = script(r#"shell(#{ command: "echo " + message.text }).stdout"#);
        let model = |_: &str, _: &str| -> engine::Answer { Ok((String::new(), Usage::default())) };
        let seen = std::sync::Mutex::new(Vec::new());
        let tool = |_: &str, a: &Value, outside: Option<&str>| {
            seen.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(outside.map(str::to_owned));
            ToolOutcome {
                value: json!({"stdout": a["command"]}),
                ..ToolOutcome::default()
            }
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
        let started = engine::Started {
            message: json!({"text": "hello"}),
            outside: Some("a stranger's message"),
        };
        let out = run_with(&def, &json!({}), &started, &env);
        assert_eq!(out.ending, Ending::Succeeded, "{:?}", out.ending);
        assert_eq!(out.output, "echo hello");
        let seen = seen.into_inner().unwrap_or_else(|e| e.into_inner());
        assert_eq!(seen, [Some("a stranger's message".to_owned())]);
    }

    #[test]
    fn generate_and_delegate_answer_with_checked_fields_when_given_a_reply_map() {
        let src = r#"
            let r = generate("Rate it", (), #{ score: "number", level: ["low", "high"], why: "text?" });
            let a = delegate(#{ agent: "Ann", task: "Count", reply: #{ total: "number" } });
            `${r.score} ${r.level} ${r.why == ()} ${a.total}`
        "#;
        let (out, seen) = go(src, json!({}));
        assert_eq!(out.ending, Ending::Succeeded, "{:?}", out.ending);
        assert_eq!(out.output, "7 high true 5");
        let (_, args, _) = &seen[0];
        assert!(args.get("reply").is_none(), "{args}");
        assert!(
            args["task"]
                .as_str()
                .is_some_and(|t| t.contains("- total: a number"))
        );
        let (out, _) = go(r#"generate("x", (), #{ a: "date" })"#, json!({}));
        let Ending::Failed { error, .. } = &out.ending else {
            panic!("{:?}", out.ending)
        };
        assert!(error.contains("write text, number"), "{error}");
    }

    #[test]
    fn tools_take_a_map_and_their_results_are_values_the_script_reaches_into() {
        let src = r#"
            let r = shell(#{ command: "hi " + inputs.who });
            let issues = mcp::gh::list_issues(#{ repo: "a/b" });
            r.stdout + ": " + issues.map(|i| i.title).reduce(|a, b| a + b)
        "#;
        let (out, seen) = go(src, json!({"who": "you"}));
        assert_eq!(out.ending, Ending::Succeeded, "{:?}", out.ending);
        assert_eq!(out.output, "hi you: ab");
        assert_eq!(seen[0].0, "shell");
        assert_eq!(
            seen[1],
            ("mcp__gh__list_issues".into(), json!({"repo": "a/b"}), false)
        );
        assert_eq!(out.steps.len(), 2);
        assert_eq!(out.steps[0].id, "line 2");
        use crate::workflow::script_check::Ty;
        let Some(Ty::List(item)) = out.shapes.get("mcp__gh__list_issues") else {
            panic!("{:?}", out.shapes)
        };
        assert!(matches!(&**item, Ty::Obj(f, false) if f.contains_key("title")));
        assert!(!out.steps[0].running);
    }

    #[test]
    fn after_outside_text_comes_in_every_later_tool_call_is_reviewed() {
        let src = r#"shell(#{command: "a"}); web_fetch(#{url: "x"}); shell(#{command: "b"}); 1"#;
        let (_, seen) = go(src, json!({}));
        let flags: Vec<bool> = seen.iter().map(|s| s.2).collect();
        assert_eq!(flags, [false, false, true]);
    }

    #[test]
    fn a_tool_error_can_be_caught_and_otherwise_fails_the_run_at_its_line() {
        let caught = r#"let r = ""; try { tool("nope", #{}) } catch (e) { r = "caught: " + e } r"#;
        let (out, _) = go(caught, json!({}));
        assert_eq!(out.output, "caught: no tool nope");
        let (out, _) = go("let x = 1;\ntool(\"nope\", #{})", json!({}));
        assert_eq!(
            out.ending,
            Ending::Failed {
                step: "line 2".into(),
                error: "no tool nope".into()
            }
        );
    }

    #[test]
    fn the_model_writes_and_chooses_and_other_workflows_run_with_their_inputs() {
        let src = r#"
            let w = generate("write", #{ x: 1 });
            let d = decide("ok?", ["yes", "no"], w);
            let n = run_flow("double", #{ n: 21 });
            w + " " + d + " " + n
        "#;
        let (out, _) = go(src, json!({}));
        assert_eq!(out.output, "written yes 42", "{:?}", out.ending);
        assert_eq!(out.usage.calls, 2);
        let (out, _) = go(r#"run_flow("missing")"#, json!({}));
        assert!(matches!(out.ending, Ending::Failed { .. }));
    }

    #[test]
    fn a_script_cannot_import_or_loop_without_end_and_stop_ends_it() {
        let (out, _) = go(r#"import "x" as y; 1"#, json!({}));
        assert!(
            matches!(out.ending, Ending::Failed { .. }),
            "{:?}",
            out.ending
        );
        let (out, _) = go("loop { }", json!({}));
        match out.ending {
            Ending::Failed { error, .. } => assert!(error.contains("operations"), "{error}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn too_many_calls_fail_the_run() {
        let (out, seen) = go(r#"for i in 0..600 { shell(#{command: "x"}); }"#, json!({}));
        assert_eq!(seen.len(), MAX_CALLS);
        assert!(matches!(out.ending, Ending::Failed { .. }));
    }

    #[test]
    fn what_a_script_calls_is_read_from_its_code() {
        let src = r#"
            shell(#{ command: "ls" }); shell(#{ command: "pwd" });
            mcp::gh::list(#{});
            tool("mcp__x__get-one", #{});
            delegate(#{ agent: "News Team", task: "rank" });
            run_flow("Daily"); run_flow("daily");
        "#;
        let u = uses(src);
        assert_eq!(
            u.tools,
            ["shell", "mcp__gh__list", "mcp__x__get-one", "delegate"]
        );
        assert_eq!(u.flows, ["Daily"]);
        assert_eq!(u.agents, ["News Team"]);
    }

    /// Runs `src`, or resumes it from `from` with `decision`, counting the shell calls made.
    fn pausing(src: &str, from: Option<(Snapshot, Decision)>) -> (Outcome, usize) {
        let made = Mutex::new(0usize);
        let tool = |_: &str, args: &Value, _: Option<&str>| {
            *made.lock().unwrap() += 1;
            ToolOutcome {
                value: json!({"exit_code": 0, "stdout": args["command"], "stderr": ""}),
                ..ToolOutcome::default()
            }
        };
        let model = |_: &str, _: &str| -> engine::Answer { Ok(("x".into(), Usage::default())) };
        let cancel = Arc::new(AtomicBool::new(false));
        let flow = |_: &str| None;
        let env = Env {
            tool: &tool,
            model: &model,
            cancel: &cancel,
            flow: &flow,
            progress: None,
        };
        let out = match from {
            None => run(&script(src), &json!({"n": 1}), &env),
            Some((snap, decision)) => resume(&script(src), snap, decision, &env),
        };
        (out, made.into_inner().unwrap())
    }

    #[test]
    fn an_ask_pauses_and_the_run_goes_on_without_making_its_calls_again() {
        let src = "let a = shell(#{ command: \"one\" });\nask(\"Go on?\");\nlet b = shell(#{ command: \"two\" });\na.stdout + b.stdout + inputs.n";
        let (out, made) = pausing(src, None);
        assert_eq!(made, 1);
        assert_eq!(
            out.ending,
            Ending::Waiting {
                step: "line 2".into(),
                prompt: "Go on?".into(),
                until: None
            }
        );
        // Kept as JSON, as the app keeps it, and read back.
        let snap: Snapshot =
            serde_json::from_value(serde_json::to_value(out.snapshot.unwrap()).unwrap()).unwrap();
        let (done, made) = pausing(src, Some((snap.clone(), Decision::Go)));
        assert_eq!(done.ending, Ending::Succeeded, "{:?}", done.ending);
        assert_eq!(done.output, "onetwo1");
        assert_eq!(made, 1, "only the call after the pause is made");
        assert_eq!(done.steps.len(), 3);

        let caught = src.replace(
            "ask(\"Go on?\");",
            "let r = \"\"; try { ask(\"Go on?\") } catch (e) { r = e }",
        );
        let (out, _) = pausing(&caught, None);
        let (declined, _) = pausing(&caught, Some((out.snapshot.unwrap(), Decision::Declined)));
        assert_eq!(
            declined.ending,
            Ending::Succeeded,
            "a decline can be caught: {:?}",
            declined.ending
        );

        let changed = src.replace("\"one\"", "\"uno\"");
        let (refused, made) = pausing(&changed, Some((snap, Decision::Go)));
        assert!(
            matches!(&refused.ending, Ending::Failed { error, .. } if error.contains("changed"))
        );
        assert_eq!(made, 0);
    }

    #[test]
    fn a_long_wait_pauses_until_a_time_and_a_catch_cannot_keep_the_pause() {
        let (out, made) = pausing(
            "try { wait(3600) } catch { }\nshell(#{ command: \"after\" })",
            None,
        );
        assert_eq!(made, 0, "nothing after the pause runs");
        match out.ending {
            Ending::Waiting { until: Some(t), .. } => {
                assert!(t > super::super::pause::unix_now() + 3000)
            }
            other => panic!("{other:?}"),
        }
        let (out, _) = pausing("wait(0)", None);
        assert!(matches!(out.ending, Ending::Failed { .. }));
    }
}
