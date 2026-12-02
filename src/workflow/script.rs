//! Script workflows: a workflow written as Rhai code (see `docs/script-builder.md`). Tools are
//! functions taking a map, `shell(#{ command: "ls" })`, `mcp::github::list_issues(#{ .. })`, and
//! go through [`Env::tool`] like a step's, so the guardrails see every call. The model is reached
//! through `generate` and `decide`, other workflows through `run_flow`.
//!
//! Rhai's functions must own what they hold and [`Env`] borrows, so the script runs on a thread of
//! its own and each call is a request down a channel to the run's thread, which makes the call,
//! logs it and answers.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use rhai::{Dynamic, Engine, EvalAltResult, Module, NativeCallContext, Position};
use serde_json::{Map, Value, json};

use super::definition::{Definition, STEP_TOOLS};
use super::engine::{self, Ending, Env, Outcome, StepLog, Usage};
use super::template::as_text;
use crate::runs::clip;

/// Rhai operations one run may take. Time spent inside tools is not counted.
pub const MAX_OPERATIONS: u64 = 10_000_000;
/// Tool, model and workflow calls one run may make.
pub const MAX_CALLS: usize = 500;
/// The root of MCP calls: `mcp::server::tool(#{..})`.
const MCP: &str = "mcp";
/// Reaches a tool by its exact name, for one Rhai cannot spell.
const TOOL: &str = "tool";
const GENERATE: &str = "generate";
const DECIDE: &str = "decide";
const RUN_FLOW: &str = "run_flow";
/// How much of a call's result its log line keeps.
const LOG_OUTPUT: usize = 4000;
const STOPPED: &str = "stopped";

/// The tools a script calls by their plain name.
fn plain_tools() -> impl Iterator<Item = &'static str> {
    STEP_TOOLS.into_iter().chain([
        crate::tools::DELEGATE,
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

`${lines.len()} files`
"#;

/// What a script asks the run to do.
enum Call {
    Tool(String),
    Generate {
        instruction: String,
        data: Value,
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
static PARSER: LazyLock<Engine> = LazyLock::new(|| {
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

/// One problem the checker found, where it is.
#[derive(Clone, PartialEq, Debug)]
pub struct Problem {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// The real name of the tool a call names, if it names one: `shell` is `shell`,
/// `mcp::github::list` is `mcp__github__list`.
fn tool_of(call: &rhai::FnCallExpr) -> Option<String> {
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

/// What is wrong with `src` that can be told without running it: what cannot be parsed, a module
/// that is not `mcp`, a tool that is not there, and for a tool whose argument map is written out,
/// keys it does not take, required ones left out and plain values of the wrong type. `schema`
/// gives a tool's JSON schema by its real name, `None` when there is no such tool.
pub fn check(src: &str, schema: &dyn Fn(&str) -> Option<Value>) -> Vec<Problem> {
    let ast = match PARSER.compile(src) {
        Ok(ast) => ast,
        Err(e) => {
            return vec![Problem {
                line: e.position().line().unwrap_or(1),
                column: e.position().position().unwrap_or(1),
                message: e.err_type().to_string(),
            }];
        }
    };
    let mut found = Vec::new();
    ast.walk(&mut |path: &[rhai::ASTNode]| {
        if let Some(rhai::ASTNode::Expr(rhai::Expr::FnCall(call, pos))) = path.last() {
            check_call(call, *pos, schema, &mut found);
        }
        true
    });
    found.sort_by_key(|p| (p.line, p.column));
    found
}

fn check_call(
    call: &rhai::FnCallExpr,
    pos: Position,
    schema: &dyn Fn(&str) -> Option<Value>,
    found: &mut Vec<Problem>,
) {
    let mut say = |pos: Position, message: String| {
        found.push(Problem {
            line: pos.line().unwrap_or(1),
            column: pos.position().unwrap_or(1),
            message,
        });
    };
    let path: Vec<&str> = call
        .namespace
        .path
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    match path.as_slice() {
        [] | [MCP, _] => {}
        [MCP] => {
            return say(
                pos,
                format!("write an MCP tool as mcp::server::{}", call.name),
            );
        }
        _ => return say(pos, format!("there is no module {}", path.join("::"))),
    }
    if path.is_empty()
        && matches!(call.name.as_str(), TOOL | RUN_FLOW)
        && !matches!(call.args.first(), Some(rhai::Expr::StringConstant(..)))
    {
        return say(
            pos,
            format!(
                "write the name {} takes out in quotes, so the run can have it ready",
                call.name
            ),
        );
    }
    if path.is_empty() && call.name == TOOL {
        if let Some(rhai::Expr::StringConstant(t, _)) = call.args.first()
            && schema(t).is_none()
        {
            say(pos, format!("there is no tool {t}"));
        }
        return;
    }
    let Some(tool) = tool_of(call) else { return };
    if tool == crate::tools::DELEGATE && arg_text(call, "agent").is_none() {
        say(
            pos,
            "write the team member's name out in quotes: delegate(#{ agent: \"Name\", task: .. })"
                .to_owned(),
        );
    }
    let Some(schema) = schema(&tool) else {
        return say(pos, format!("there is no tool {tool}"));
    };
    let Some(first) = call.args.first() else {
        return say(
            pos,
            format!("{tool} takes a map of arguments: {}(#{{ .. }})", call.name),
        );
    };
    if call.args.len() > 1 {
        say(pos, format!("{tool} takes one map of arguments"));
    }
    let rhai::Expr::Map(map, map_pos) = first else {
        // A map made elsewhere is checked when it runs.
        return;
    };
    let props = schema.get("properties").and_then(Value::as_object);
    let given: BTreeSet<&str> = map.0.iter().map(|(k, _)| k.name.as_str()).collect();
    for (key, value) in map.0.iter() {
        let Some(prop) = props.and_then(|p| p.get(key.name.as_str())) else {
            let known = props
                .map(|p| p.keys().cloned().collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            say(
                key.pos,
                format!(
                    "{tool} has no argument {:?}; it takes: {known}",
                    key.name.as_str()
                ),
            );
            continue;
        };
        if let (Some(want), Some(got)) = (
            prop.get("type").and_then(Value::as_str),
            literal_type(value),
        ) && !fits(want, got)
        {
            say(
                value.position(),
                format!("{} is {}, not {}", key.name, plain(want), plain(got)),
            );
        }
    }
    let required = schema.get("required").and_then(Value::as_array);
    for r in required.into_iter().flatten().filter_map(Value::as_str) {
        if !given.contains(r) {
            say(*map_pos, format!("{tool} needs {r:?}"));
        }
    }
}

/// The JSON type of a plain value written out, if it is one.
fn literal_type(e: &rhai::Expr) -> Option<&'static str> {
    Some(match e {
        rhai::Expr::StringConstant(..) | rhai::Expr::InterpolatedString(..) => "string",
        rhai::Expr::IntegerConstant(..) => "integer",
        rhai::Expr::FloatConstant(..) => "number",
        rhai::Expr::BoolConstant(..) => "boolean",
        rhai::Expr::Array(..) => "array",
        rhai::Expr::Map(..) => "object",
        _ => return None,
    })
}

/// A JSON type in words.
fn plain(kind: &str) -> &str {
    match kind {
        "string" => "text",
        "integer" => "a whole number",
        "number" => "a number",
        "boolean" => "true or false",
        "array" => "a list",
        "object" => "a map",
        other => other,
    }
}

fn fits(want: &str, got: &str) -> bool {
    want == got || (want == "number" && got == "integer")
}

/// What a script calls, as far as its code says: the tools, the workflows `run_flow` names and
/// the team members `delegate` hands to, each once, so a run can have them ready. Names that are
/// not written out cannot be known here; [`check`] asks for them to be.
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

/// The text written for `key` in a call's argument map, when it is written out.
fn arg_text(call: &rhai::FnCallExpr, key: &str) -> Option<String> {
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

fn json_of(v: &Dynamic) -> Result<Value, Box<EvalAltResult>> {
    rhai::serde::from_dynamic(v)
}

/// The engine a run uses: the shared limits and helpers, a higher operation budget, Stop, and
/// every function that reaches out sending its request down `tx`.
fn engine_for(ast: &rhai::AST, tx: mpsc::Sender<Request>, env: &Env) -> Engine {
    let mut e = super::expr::base();
    e.set_max_operations(MAX_OPERATIONS);
    let stop = Arc::clone(env.cancel);
    e.on_progress(move |_| stop.load(Ordering::Relaxed).then(|| STOPPED.into()));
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
}

impl Dispatch<'_, '_> {
    fn tell(&self) {
        if let Some(watch) = self.env.progress {
            watch(&self.out.steps);
        }
    }

    fn handle(&mut self, req: &Request) -> Result<Value, String> {
        if self.env.cancel.load(Ordering::Relaxed) {
            return Err(STOPPED.to_owned());
        }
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
                let done = (env.tool)(name, args, self.outside);
                if self.outside.is_none() {
                    self.outside = done.outside;
                }
                match done.error {
                    Some(why) => Err(why),
                    None => Ok(done.value),
                }
            }
            Call::Generate { instruction, data } => {
                let mut msg = format!("INSTRUCTION:\n{instruction}");
                if !data.is_null() {
                    msg.push_str(&format!("\n\nDATA:\n{data}"));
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

fn empty() -> Outcome {
    Outcome {
        ending: Ending::Succeeded,
        output: String::new(),
        steps: Vec::new(),
        usage: Usage::default(),
        snapshot: None,
        memos: Vec::new(),
        outside: None,
    }
}

pub(super) fn run_nested(
    src: &str,
    inputs: &Value,
    env: &Env,
    flows: Vec<String>,
) -> (Outcome, Value) {
    let mut d = Dispatch {
        env,
        out: empty(),
        calls: 0,
        outside: None,
        flows,
    };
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
    let engine = engine_for(&ast, tx, env);
    let inputs = rhai::serde::to_dynamic(inputs).unwrap_or(Dynamic::UNIT);
    let result = std::thread::scope(|s| {
        let worker = s.spawn(move || {
            let mut scope = rhai::Scope::new();
            scope.push_constant_dynamic("inputs", inputs);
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
    d.out.outside = d.outside;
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
                _ => ToolOutcome {
                    error: Some(format!("no tool {name}")),
                    ..ToolOutcome::default()
                },
            }
        };
        let model = |_: &str, msg: &str| -> engine::Answer {
            let reply = if msg.starts_with("QUESTION") {
                "yes"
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
    fn the_check_finds_unknown_tools_and_arguments_missing_ones_and_wrong_types() {
        let schema = |name: &str| match name {
            "shell" => Some(json!({
                "properties": {"command": {"type": "string"}, "timeout": {"type": "number"}},
                "required": ["command"]
            })),
            _ => None,
        };
        let src = "shell(#{ comand: \"ls\" });\nshell(#{ command: 1, timeout: 2 });\nmcp::gh::nope(#{});\nfoo::bar();\nlet ok = shell(#{ command: \"x\" });";
        let found: Vec<String> = check(src, &schema)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(found.len(), 5, "{found:#?}");
        assert_eq!(found[0], "line 1: shell needs \"command\"");
        assert!(found[1].starts_with("line 1: shell has no argument \"comand\""));
        assert_eq!(found[2], "line 2: command is text, not a whole number");
        assert_eq!(found[3], "line 3: there is no tool mcp__gh__nope");
        assert_eq!(found[4], "line 4: there is no module foo");
        assert_eq!(check("let x = ;", &schema)[0].line, 1);
        let named = check("let w = \"x\"; run_flow(w); tool(\"gone\", #{})", &schema);
        assert_eq!(named.len(), 2, "{named:?}");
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
}
