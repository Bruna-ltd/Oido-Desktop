//! A workflow definition: what a run is given (inputs), the steps it takes, and how to tell it
//! worked. Modelled on `oido-core`'s so a definition reads the same in both. A step is a tool call,
//! a piece of writing by the model, a choice among fixed options, a value built from others, or a
//! container that picks (`if`, `switch`) or repeats (`for_each`, `while`) steps inside it. A
//! definition that passes [`validate`] can only fail when it runs, on data.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{expr, template};
use crate::schedule::timing::Timing;

pub const TOOL: &str = "tool";
pub const GENERATE: &str = "generate";
pub const DECIDE: &str = "decide";
pub const IF: &str = "if";
pub const SWITCH: &str = "switch";
pub const FOR_EACH: &str = "for_each";
pub const WHILE: &str = "while";
pub const SET: &str = "set";
pub const TRY: &str = "try";
pub const FLOW: &str = "flow";
pub const CODE: &str = "code";
pub const WAIT: &str = "wait";
pub const PARALLEL: &str = "parallel";

const KINDS: [&str; 13] = [
    TOOL, GENERATE, DECIDE, IF, SWITCH, FOR_EACH, WHILE, SET, TRY, FLOW, CODE, WAIT, PARALLEL,
];

/// The tools a workflow step may call. A flow runs on its own, so it cannot stop to ask you.
pub const STEP_TOOLS: [&str; 7] = [
    crate::tools::SHELL,
    crate::web::NAME,
    crate::files::READ,
    crate::files::WRITE,
    crate::files::EDIT,
    super::clock::DATE,
    super::clock::TIME,
];

/// Whether a tool step may call `name`: one of [`STEP_TOOLS`], a team member through `delegate`,
/// a TypeSafe tool, or an MCP tool.
pub fn is_step_tool(name: &str) -> bool {
    STEP_TOOLS.contains(&name)
        || name == crate::tools::DELEGATE
        || crate::typesafe::is_tool(name)
        || crate::mcp::is_tool(name)
}

/// Steps in a definition, those inside containers counted.
pub const MAX_STEPS: usize = 50;
/// Containers inside containers.
pub const MAX_DEPTH: usize = 5;
const MAX_OPTIONS: usize = 20;
const MAX_REPLY_FIELDS: usize = 20;
/// A loop's most rounds when it names no limit, and the most it may name.
pub const DEFAULT_ROUNDS: u32 = 100;
pub const MAX_ROUNDS: u32 = 1000;
/// Most times a `try`, or a step that says so, may run again after it fails.
pub const MAX_RETRIES: u32 = 10;
/// Longest a `try`, or a step that says so, may wait between attempts, in milliseconds.
pub const MAX_BACKOFF_MS: u32 = 60_000;
/// How deep workflows may call each other.
pub const MAX_FLOW_DEPTH: usize = 5;
/// A delay up to this long is waited out where the run is; a longer one is saved and the run goes
/// on when it is over, even after the app has been closed.
pub const INLINE_WAIT: u32 = 120;
/// The longest a `wait` may be, in seconds: a week.
pub const MAX_WAIT: u32 = 604_800;
/// Most branches one `parallel` step may run at once.
pub const MAX_BRANCHES: usize = 8;

/// Names a step may not bind: they mean something inside a body.
const RESERVED: [&str; 4] = ["inputs", "item", "index", "error"];

/// How a loop treats a round that fails.
pub const STOP: &str = "stop";
pub const CONTINUE: &str = "continue";

#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Definition {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, Input>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// A script workflow's Rhai source (see `docs/script-builder.md`). When it is set, `steps` is
    /// empty and [`super::script`] runs this instead.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub script: String,
    /// What shows a run did its job, in plain words.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub success: String,
    /// What starts a published copy of this workflow. The engine never reads it.
    #[serde(default, skip_serializing_if = "Trigger::is_manual")]
    pub trigger: Trigger,
}

/// What starts a workflow on its own. A manual one waits for you or an agent.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    #[default]
    Manual,
    /// Runs on a timing, with these values for its inputs, while the app is open.
    Schedule {
        timing: Timing,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        inputs: Map<String, Value>,
    },
    /// Runs when a channel hears a message that fits (see `docs/workflow-builder.md`, ADR-13).
    Message(MessageTrigger),
    /// A trigger a newer Oido wrote, kept as it was so saving does not lose it. It cannot be
    /// published here.
    #[serde(untagged)]
    Newer(Value),
}

/// Which messages start a workflow, and what goes back.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct MessageTrigger {
    /// `telegram`, `slack` or `whatsapp`.
    pub channel: String,
    /// The agent it runs as, by id, picked from the workflow's agents.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent: String,
    #[serde(default)]
    pub from: Senders,
    #[serde(default)]
    pub heard: Heard,
    /// Chat ids or titles it listens in; empty for any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chats: Vec<String>,
    /// A condition over `message`; empty for any message.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub when: String,
    /// Send the run's result back as a reply (messages to the bot only).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub reply: bool,
    /// Fixed values for the workflow's own inputs.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub inputs: Map<String, Value>,
}

/// Whose messages start it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Senders {
    /// The owner: the paired person marked trusted.
    Trusted,
    #[default]
    Paired,
    /// Anyone at all; what they write is outside text.
    Anyone,
}

/// Which messages it hears.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Heard {
    /// Messages to the bot.
    #[default]
    ToBot,
    /// Also what the channel sees without being written to: groups, channels, other chats.
    All,
}

/// The channels a message trigger may name.
pub const MESSAGE_CHANNELS: [&str; 3] = ["telegram", "slack", "whatsapp"];
/// What a run started by a message is given, beside its inputs.
pub const MESSAGE: &str = "message";
/// Most chats one trigger may name.
const MAX_CHATS: usize = 20;

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

impl Definition {
    /// Whether this is a script workflow rather than a tree of steps.
    pub fn is_script(&self) -> bool {
        !self.script.trim().is_empty()
    }
}

impl Trigger {
    pub fn is_manual(&self) -> bool {
        matches!(self, Trigger::Manual)
    }
}

/// A value a run starts with. One with no default is required.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Input {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// What kind of value one field of an AI reply holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    #[default]
    Text,
    Number,
    /// True or false.
    YesNo,
    /// A list of text.
    List,
    /// One of the field's `options`.
    Choice,
}

impl FieldKind {
    pub const ALL: [FieldKind; 5] = [
        Self::Text,
        Self::Number,
        Self::YesNo,
        Self::List,
        Self::Choice,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::YesNo => "yes or no",
            Self::List => "list of text",
            Self::Choice => "one of a list",
        }
    }
}

/// One field of the reply a `generate` step asks the model for.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    #[serde(default)]
    pub kind: FieldKind,
    /// What it holds inside, when it is an object or a list of objects (found from the real value).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub of: Vec<Field>,
    /// choice: the values it may be.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// May be left out: then it is null, never empty text.
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
}

/// The fields a script writes as a map: `#{score: "number", tags: "list", due: "text?",
/// priority: ["low", "high"]}`. A list is a choice; a trailing `?` makes a field optional.
pub fn fields_of_map(map: &Map<String, Value>) -> Result<Vec<Field>, String> {
    if map.len() > MAX_REPLY_FIELDS {
        return Err(format!("a reply may have up to {MAX_REPLY_FIELDS} fields"));
    }
    map.iter()
        .map(|(name, v)| {
            let field = |kind, options, optional| Field {
                name: name.clone(),
                kind,
                options,
                optional,
                ..Field::default()
            };
            match v {
                Value::Array(items) => {
                    let options: Vec<String> = items.iter().map(template::as_text).collect();
                    let distinct: BTreeSet<String> =
                        options.iter().map(|o| o.trim().to_lowercase()).collect();
                    if options.is_empty()
                        || options.len() > MAX_OPTIONS
                        || distinct.len() != options.len()
                        || distinct.contains("")
                    {
                        return Err(format!(
                            "the field {name} needs 1 to {MAX_OPTIONS} different options"
                        ));
                    }
                    Ok(field(FieldKind::Choice, options, false))
                }
                Value::String(t) => {
                    let (kind, optional) = match t.trim().strip_suffix('?') {
                        Some(k) => (k.trim(), true),
                        None => (t.trim(), false),
                    };
                    let kind = match kind {
                        "text" => FieldKind::Text,
                        "number" => FieldKind::Number,
                        "yes_no" => FieldKind::YesNo,
                        "list" => FieldKind::List,
                        other => {
                            return Err(format!(
                                "the field {name} is {other:?}: write text, number, yes_no or list (a ? after it for optional), or a list of options"
                            ));
                        }
                    };
                    Ok(field(kind, Vec::new(), optional))
                }
                _ => Err(format!(
                    "the field {name} needs its kind as text, or a list of options"
                )),
            }
        })
        .collect()
}

/// The map a script writes for `fields`: the other way from [`fields_of_map`].
pub fn map_of_fields(fields: &[Field]) -> Map<String, Value> {
    fields
        .iter()
        .map(|f| {
            let kind = match f.kind {
                FieldKind::Choice => {
                    return (f.name.clone(), serde_json::json!(f.options));
                }
                FieldKind::Text => "text",
                FieldKind::Number => "number",
                FieldKind::YesNo => "yes_no",
                FieldKind::List => "list",
            };
            let q = if f.optional { "?" } else { "" };
            (f.name.clone(), Value::String(format!("{kind}{q}")))
        })
        .collect()
}

/// One case of a `switch`: the steps run when its value equals the one switched on.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Case {
    /// An expression; its value is compared with the `on` value.
    pub when: String,
    #[serde(default)]
    pub steps: Vec<Step>,
}

/// One branch of a `parallel` step: a name for its result, and the steps it runs.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Branch {
    pub name: String,
    #[serde(default)]
    pub steps: Vec<Step>,
}

#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    pub kind: String,
    /// Names the result so later steps can reference it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    /// A note for whoever reads the workflow, of any step. The engine never reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    // tool
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Map<String, Value>>,
    // generate
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
    // decide
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    // if, while: an expression that is true or false
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cond: Option<String>,
    // switch
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cases: Vec<Case>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default: Vec<Step>,
    /// generate: the fields to answer with. With none the result is text; with some it is an
    /// object of these fields, checked, so later steps can use `name.field`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reply: Vec<Field>,
    /// The fields this step's result was found to have, by a model looking at a real one. Only
    /// the editor reads it, to offer them by name; the engine never does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub found: Vec<Field>,
    /// switch: run every case that matches, in order, not only the first.
    #[serde(default, skip_serializing_if = "is_false")]
    pub all: bool,
    // for_each
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over: Option<String>,
    /// What each item is called inside the body; `item` when not named.
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_error: Option<String>,
    /// for_each and while: an expression over the round's own values that says what the round
    /// gives. Without it a round gives what its last step gave.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect: Option<String>,
    // while
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
    // set: each name is bound to an expression's value, as one object
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<BTreeMap<String, String>>,
    // bodies: if has then and else; for_each and while have steps
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub then: Vec<Step>,
    #[serde(default, rename = "else", skip_serializing_if = "Vec::is_empty")]
    pub otherwise: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    // try: steps is what is tried; catch runs when it still fails, and sees `error`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catch: Vec<Step>,
    // flow: another workflow of the same agent, by name, and what to give it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Map<String, Value>>,
    // code: a script over what is in scope; its last value is the result
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    // wait: a delay in seconds, or a question to answer before going on
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve: Option<String>,
    // parallel: each branch runs at once; the result is an object of branch name to its result
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<Branch>,
}

impl Step {
    /// The name the body of a `for_each` calls its item.
    pub fn item_name(&self) -> &str {
        self.item
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or("item")
    }

    /// Fields this step has filled in, by name, for telling which ones its kind does not take.
    fn filled(&self) -> Vec<&'static str> {
        let fields: [(&str, bool); 30] = [
            ("tool", self.tool.is_some()),
            ("args", self.args.is_some()),
            ("instruction", self.instruction.is_some()),
            ("question", self.question.is_some()),
            ("options", !self.options.is_empty()),
            ("input", self.input.is_some()),
            ("cond", self.cond.is_some()),
            ("on", self.on.is_some()),
            ("cases", !self.cases.is_empty()),
            ("default", !self.default.is_empty()),
            ("all", self.all),
            ("reply", !self.reply.is_empty()),
            ("over", self.over.is_some()),
            ("as", self.item.is_some()),
            ("on_error", self.on_error.is_some()),
            ("collect", self.collect.is_some()),
            ("max", self.max.is_some()),
            ("values", self.values.is_some()),
            ("then", !self.then.is_empty()),
            ("else", !self.otherwise.is_empty()),
            ("steps", !self.steps.is_empty()),
            ("retries", self.retries.is_some()),
            ("backoff_ms", self.backoff_ms.is_some()),
            ("catch", !self.catch.is_empty()),
            ("workflow", self.workflow.is_some()),
            ("inputs", self.inputs.is_some()),
            ("script", self.script.is_some()),
            ("seconds", self.seconds.is_some()),
            ("approve", self.approve.is_some()),
            ("branches", !self.branches.is_empty()),
        ];
        fields
            .into_iter()
            .filter_map(|(name, on)| on.then_some(name))
            .collect()
    }
}

/// The kinds that may say, on the step itself, to try again when it fails or to carry on without
/// its result: those that make one value and run nothing inside them.
pub fn retried_alone(kind: &str) -> bool {
    matches!(kind, TOOL | GENERATE | DECIDE | CODE)
}

/// The fields each kind takes besides `id`, `kind`, `bind` and `notes`.
fn takes(kind: &str) -> &'static [&'static str] {
    match kind {
        TOOL => &["tool", "args", "reply", "on_error", "retries", "backoff_ms"],
        GENERATE => &["instruction", "reply", "on_error", "retries", "backoff_ms"],
        DECIDE => &[
            "question",
            "options",
            "input",
            "on_error",
            "retries",
            "backoff_ms",
        ],
        IF => &["cond", "then", "else"],
        SWITCH => &["on", "cases", "default", "all"],
        FOR_EACH => &["over", "as", "on_error", "collect", "steps"],
        WHILE => &["cond", "max", "collect", "steps"],
        SET => &["values"],
        TRY => &["retries", "backoff_ms", "steps", "catch"],
        FLOW => &["workflow", "inputs"],
        CODE => &["script", "on_error", "retries", "backoff_ms"],
        WAIT => &["seconds", "approve"],
        PARALLEL => &["branches", "on_error"],
        _ => &[],
    }
}

fn name_ok(s: &str, dash: bool) -> bool {
    let mut chars = s.chars();
    let first = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || (!dash && c == '_'));
    first
        && s.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || (dash && c == '-'))
}

fn type_ok(v: &Value, kind: &str) -> bool {
    match kind {
        "string" => v.is_string(),
        "number" => v.is_number(),
        "boolean" => v.is_boolean(),
        _ => false,
    }
}

// ---- walking the tree

/// Where a block of steps sits: the path of a step is its position among its block's steps, and
/// of a step inside another it is the step's path, the branch, then the position (`2.then.0`).
pub fn child(block: &str, i: usize) -> String {
    if block.is_empty() {
        i.to_string()
    } else {
        format!("{block}.{i}")
    }
}

pub fn branch(step: &str, name: &str) -> String {
    format!("{step}.{name}")
}

/// The name of a `switch` case's branch.
pub fn case_branch(i: usize) -> String {
    format!("case{i}")
}

/// Every step in `steps`, containers before what is inside them.
pub fn each_step<'a>(steps: &'a [Step], f: &mut impl FnMut(&'a Step)) {
    for s in steps {
        f(s);
        each_step(&s.then, f);
        each_step(&s.otherwise, f);
        for c in &s.cases {
            each_step(&c.steps, f);
        }
        each_step(&s.default, f);
        each_step(&s.steps, f);
        each_step(&s.catch, f);
        for b in &s.branches {
            each_step(&b.steps, f);
        }
    }
}

// ---- checking

struct Check<'a> {
    def: &'a Definition,
    bad: Vec<String>,
    ids: BTreeSet<String>,
    binds: BTreeSet<String>,
    count: usize,
    /// How many `parallel` branches the step being checked is inside.
    parallel: usize,
}

impl Check<'_> {
    /// What to say when the box for `field` is empty.
    fn missing(field: &str) -> String {
        match field {
            "over" => "it needs the list to repeat over".to_owned(),
            "cond" => "it needs a condition".to_owned(),
            "on" => "it needs the value to choose by".to_owned(),
            "when" => "a case needs the value it is for".to_owned(),
            other => match other.strip_prefix("value ") {
                Some(name) => format!("{name} needs a value"),
                None => format!("it needs a {other}"),
            },
        }
    }

    /// Names an expression may use here: the inputs, what is bound so far, and `extra`.
    fn names<'v>(vis: &'v [String], extra: &[&'v str]) -> Vec<&'v str> {
        std::iter::once("inputs")
            .chain(vis.iter().map(String::as_str))
            .chain(extra.iter().copied())
            .collect()
    }

    fn expression(&mut self, at: &str, field: &str, src: Option<&str>, names: &[&str]) {
        match src {
            None | Some("") => self.bad.push(format!("{at}: {}", Self::missing(field))),
            Some(src) => {
                if let Err(why) = expr::check(names, src) {
                    self.bad.push(format!("{at}: {field} {src:?}: {why}"));
                }
            }
        }
    }

    /// What a loop's `collect` may read: what its body made at any depth (empty when the list that
    /// made it did not run), its item and `index`, and the inputs.
    fn collected(&mut self, at: &str, s: &Step, end: &[String]) {
        let Some(src) = s.collect.as_deref().filter(|c| !c.trim().is_empty()) else {
            return;
        };
        let inside = bound_in(&s.steps);
        let names: Vec<&str> = std::iter::once("inputs")
            .chain(end.iter().map(String::as_str))
            .chain(inside.iter().map(String::as_str))
            .collect();
        self.expression(at, "collect", Some(src), &names);
    }

    /// References in text must name an input that is declared or something bound earlier, and an
    /// expression in text must read as one over the same names.
    fn references(&mut self, at: &str, refs: &[template::Ref], vis: &[String]) {
        for r in refs {
            if r.expr {
                let names = Self::names(vis, &[]);
                if let Err(why) = expr::check(&names, &r.path) {
                    self.bad.push(format!("{at}: {{{{= {}}}}}: {why}", r.path));
                }
                continue;
            }
            let path = &r.path;
            let root = path.split('.').next().unwrap_or_default();
            if root == "inputs" {
                let key = path.split('.').nth(1).unwrap_or_default();
                if !self.def.inputs.contains_key(key) {
                    self.bad.push(format!(
                        "{at}: {{{{{path}}}}} names an input that is not declared"
                    ));
                }
            } else if !vis.iter().any(|v| v == root) {
                self.bad.push(format!(
                    "{at}: {{{{{path}}}}} refers to {root:?}, which no earlier step binds"
                ));
            }
        }
    }

    /// A block of steps. What they bind is seen by later steps of the block, and by nothing outside.
    fn block(
        &mut self,
        steps: &[Step],
        prefix: &str,
        mut vis: Vec<String>,
        depth: usize,
    ) -> Vec<String> {
        for (i, s) in steps.iter().enumerate() {
            let label = if prefix.is_empty() {
                (i + 1).to_string()
            } else {
                format!("{prefix}.{}", i + 1)
            };
            self.step(s, &label, &mut vis, depth);
        }
        vis
    }

    /// A body: a block that also sees `extra`, and that has to have something in it. Gives what is
    /// in sight at its end.
    fn body(
        &mut self,
        at: &str,
        steps: &[Step],
        label: &str,
        vis: &[String],
        extra: &[&str],
        depth: usize,
    ) -> Vec<String> {
        if steps.is_empty() {
            self.bad
                .push(format!("{at}: needs at least one step inside"));
        }
        let mut inside = vis.to_vec();
        inside.extend(extra.iter().map(|e| (*e).to_owned()));
        self.block(steps, label, inside, depth)
    }

    /// A message trigger's own settings.
    fn message_trigger(&mut self, m: &MessageTrigger) {
        if !MESSAGE_CHANNELS.contains(&m.channel.as_str()) {
            self.bad.push(format!(
                "trigger: {:?} is not a channel; it is one of {}",
                m.channel,
                MESSAGE_CHANNELS.join(", ")
            ));
        }
        if m.chats.len() > MAX_CHATS || m.chats.iter().any(|c| c.trim().is_empty()) {
            self.bad.push(format!(
                "trigger: name up to {MAX_CHATS} chats, none of them empty"
            ));
        }
        if !m.when.trim().is_empty()
            && let Err(why) = expr::check(&[MESSAGE], &m.when)
        {
            self.bad.push(format!("trigger: when {:?}: {why}", m.when));
        }
    }

    /// The reply fields of a step that asks for them: named plainly, different, at most
    /// [`MAX_REPLY_FIELDS`], and a choice with its options.
    fn reply(&mut self, s: &Step, at: &str) {
        let names: BTreeSet<&str> = s.reply.iter().map(|f| f.name.as_str()).collect();
        if s.reply.len() > MAX_REPLY_FIELDS {
            self.bad.push(format!(
                "{at}: a reply may have up to {MAX_REPLY_FIELDS} fields"
            ));
        } else if s.reply.iter().any(|f| !name_ok(&f.name, false)) {
            self.bad.push(format!(
                "{at}: each reply field needs a name of letters, digits and underscores"
            ));
        } else if names.len() != s.reply.len() {
            self.bad
                .push(format!("{at}: the reply fields must have different names"));
        }
        for f in s.reply.iter().filter(|f| f.kind == FieldKind::Choice) {
            let distinct: BTreeSet<String> =
                f.options.iter().map(|o| o.trim().to_lowercase()).collect();
            if f.options.is_empty()
                || f.options.len() > MAX_OPTIONS
                || distinct.len() != f.options.len()
                || distinct.contains("")
            {
                self.bad.push(format!(
                    "{at}: the field {} needs 1 to {MAX_OPTIONS} different options",
                    f.name
                ));
            }
        }
    }

    fn step(&mut self, s: &Step, label: &str, vis: &mut Vec<String>, depth: usize) {
        self.count += 1;
        let at = format!("step {label} ({:?})", s.id);
        if !name_ok(&s.id, true) {
            self.bad.push(format!(
                "{at}: an id is letters, digits, - and _, starting with a letter"
            ));
        } else if !self.ids.insert(s.id.clone()) {
            self.bad.push(format!("{at}: another step has this id"));
        }
        if !KINDS.contains(&s.kind.as_str()) {
            self.bad.push(format!(
                "{at}: {:?} is not a step kind; they are {}",
                s.kind,
                KINDS.join(", ")
            ));
        } else {
            let taken = takes(&s.kind);
            for field in s.filled() {
                if !taken.contains(&field) {
                    self.bad
                        .push(format!("{at}: a {} step has no {field}", s.kind));
                }
            }
        }
        let container = matches!(
            s.kind.as_str(),
            IF | SWITCH | FOR_EACH | WHILE | TRY | FLOW | PARALLEL
        );
        if container && depth >= MAX_DEPTH {
            self.bad.push(format!(
                "{at}: steps are inside each other more than {MAX_DEPTH} deep"
            ));
            return;
        }
        if s.retries.is_some_and(|r| r > MAX_RETRIES) {
            self.bad
                .push(format!("{at}: retries is 0 to {MAX_RETRIES}"));
        }
        if s.backoff_ms.is_some_and(|b| b > MAX_BACKOFF_MS) {
            self.bad.push(format!(
                "{at}: the wait between attempts is at most {MAX_BACKOFF_MS} milliseconds"
            ));
        }
        if let Some(v) = s.on_error.as_deref()
            && v != STOP
            && v != CONTINUE
        {
            self.bad
                .push(format!("{at}: on_error is {STOP} or {CONTINUE}, not {v:?}"));
        }
        let below = depth + 1;
        let mut refs: Vec<template::Ref> = Vec::new();
        match s.kind.as_str() {
            TOOL => {
                match s.tool.as_deref() {
                    None | Some("") => self.bad.push(format!("{at}: a tool step needs a tool")),
                    Some(t) if !is_step_tool(t) => {
                        self.bad.push(format!(
                            "{at}: {t:?} is not a tool a workflow can use; they are {}, a TypeSafe tool such as typesafe_yes_no, or an MCP tool such as mcp__server__tool",
                            STEP_TOOLS.join(", ")
                        ));
                    }
                    _ => {}
                }
                if let Some(args) = &s.args {
                    template::refs_in(&Value::Object(args.clone()), &mut refs);
                }
                // A built-in tool's schema says what it can't run without; delegate is checked below.
                if let Some(t) = s.tool.as_deref().filter(|t| *t != crate::tools::DELEGATE)
                    && let Some(spec) = crate::tools::registered().into_iter().find(|x| x.name == t)
                {
                    let given = |k: &str| {
                        s.args.as_ref().and_then(|a| a.get(k)).is_some_and(|v| {
                            !v.is_null() && v.as_str().is_none_or(|v| !v.trim().is_empty())
                        })
                    };
                    for k in spec.schema["required"].as_array().into_iter().flatten() {
                        if let Some(k) = k.as_str().filter(|k| !given(k)) {
                            self.bad.push(format!("{at}: {t} needs `{k}`"));
                        }
                    }
                }
                if s.tool.as_deref() == Some(crate::tools::DELEGATE) {
                    // The team member is fixed, so it is known and ready before the run starts.
                    let who = s
                        .args
                        .as_ref()
                        .and_then(|a| a.get("agent"))
                        .and_then(Value::as_str);
                    if who.is_none_or(|w| w.trim().is_empty() || !template::find_refs(w).is_empty())
                    {
                        self.bad.push(format!(
                            "{at}: delegate needs `agent`, the name of a team member, as fixed text"
                        ));
                    }
                    if s.args
                        .as_ref()
                        .and_then(|a| a.get("task"))
                        .and_then(Value::as_str)
                        .is_none_or(|t| t.trim().is_empty())
                    {
                        self.bad.push(format!(
                            "{at}: delegate needs `task`, what the team member is to do"
                        ));
                    }
                    if !s.reply.is_empty()
                        && s.args
                            .as_ref()
                            .and_then(|a| a.get("background"))
                            .and_then(Value::as_bool)
                            == Some(true)
                    {
                        self.bad.push(format!(
                            "{at}: a background agent's answer is never waited for, so it cannot have reply fields"
                        ));
                    }
                    self.reply(s, &at);
                } else if !s.reply.is_empty() {
                    self.bad
                        .push(format!("{at}: only an AI step or Ask an agent has reply fields"));
                }
            }
            GENERATE => {
                match s.instruction.as_deref() {
                    None | Some("") => self
                        .bad
                        .push(format!("{at}: a generate step needs an instruction")),
                    Some(t) => refs.extend(template::find_refs(t)),
                }
                self.reply(s, &at);
            }
            DECIDE => {
                match s.question.as_deref() {
                    None | Some("") => self
                        .bad
                        .push(format!("{at}: a decide step needs a question")),
                    Some(q) if !template::find_refs(q).is_empty() => {
                        self.bad.push(format!(
                            "{at}: the question is fixed text; put the value to judge in `input`"
                        ));
                    }
                    _ => {}
                }
                let opts: BTreeSet<&String> = s.options.iter().collect();
                if s.options.len() < 2 || s.options.len() > MAX_OPTIONS {
                    self.bad.push(format!(
                        "{at}: a decide step needs 2 to {MAX_OPTIONS} options"
                    ));
                } else if opts.len() != s.options.len()
                    || s.options.iter().any(|o| o.trim().is_empty())
                {
                    self.bad
                        .push(format!("{at}: the options must be different and not empty"));
                }
                match s.input.as_deref() {
                    None | Some("") => self
                        .bad
                        .push(format!("{at}: a decide step needs an input to judge")),
                    Some(t) => refs.extend(template::find_refs(t)),
                }
                if s.bind.as_deref().is_none_or(str::is_empty) {
                    self.bad.push(format!("{at}: a decide step needs a bind: its answer is only useful when something reads it"));
                }
            }
            IF => {
                let names = Self::names(vis, &[]);
                self.expression(&at, "cond", s.cond.as_deref(), &names);
                self.body(&at, &s.then, label, vis, &[], below);
                if !s.otherwise.is_empty() {
                    self.block(&s.otherwise, label, vis.clone(), below);
                }
            }
            SWITCH => {
                let names = Self::names(vis, &[]);
                self.expression(&at, "on", s.on.as_deref(), &names);
                if s.cases.is_empty() || s.cases.len() > MAX_OPTIONS {
                    self.bad
                        .push(format!("{at}: a switch needs 1 to {MAX_OPTIONS} cases"));
                }
                for (n, c) in s.cases.iter().enumerate() {
                    let at_case = format!("{at}, case {}", n + 1);
                    self.expression(&at_case, "when", Some(c.when.as_str()), &names);
                    self.body(&at_case, &c.steps, label, vis, &[], below);
                }
                if !s.default.is_empty() {
                    self.block(&s.default, label, vis.clone(), below);
                }
            }
            FOR_EACH => {
                let names = Self::names(vis, &[]);
                self.expression(&at, "over", s.over.as_deref(), &names);
                if let Some(n) = s.item.as_deref().filter(|n| !n.is_empty())
                    && (!name_ok(n, false) || RESERVED.contains(&n) && n != "item")
                {
                    self.bad.push(format!(
                        "{at}: the item name {n:?} must be letters, digits and underscores, and not one the engine uses"
                    ));
                }
                let item = s.item_name().to_owned();
                let end = self.body(&at, &s.steps, label, vis, &[item.as_str(), "index"], below);
                self.collected(&at, s, &end);
            }
            WHILE => {
                // The body runs first and the condition then reads what it bound.
                let end = self.body(&at, &s.steps, label, vis, &["index"], below);
                let names: Vec<&str> = std::iter::once("inputs")
                    .chain(end.iter().map(String::as_str))
                    .collect();
                self.expression(&at, "cond", s.cond.as_deref(), &names);
                self.collected(&at, s, &end);
                if s.max.is_some_and(|m| m == 0 || m > MAX_ROUNDS) {
                    self.bad
                        .push(format!("{at}: max is 1 to {MAX_ROUNDS} rounds"));
                }
            }
            TRY => {
                self.body(&at, &s.steps, label, vis, &[], below);
                if !s.catch.is_empty() {
                    self.block(
                        &s.catch,
                        label,
                        [vis.as_slice(), &["error".to_owned()]].concat(),
                        below,
                    );
                }
            }
            PARALLEL => {
                if s.branches.is_empty() || s.branches.len() > MAX_BRANCHES {
                    self.bad.push(format!(
                        "{at}: a parallel step needs 1 to {MAX_BRANCHES} branches"
                    ));
                }
                let mut named = BTreeSet::new();
                for (n, b) in s.branches.iter().enumerate() {
                    let at_branch = format!("{at}, branch {}", n + 1);
                    if !name_ok(&b.name, false) {
                        self.bad.push(format!(
                            "{at_branch}: a name is letters, digits and underscores, starting with a letter or underscore"
                        ));
                    } else if !named.insert(b.name.as_str()) {
                        self.bad
                            .push(format!("{at_branch}: another branch has this name"));
                    }
                    self.parallel += 1;
                    self.body(&at_branch, &b.steps, label, vis, &[], below);
                    self.parallel -= 1;
                }
            }
            WAIT => match (s.seconds, s.approve.as_deref().map(str::trim)) {
                (Some(_), Some(_)) => self
                    .bad
                    .push(format!("{at}: a wait is a delay or an approval, not both")),
                (None, None | Some("")) => self.bad.push(format!(
                    "{at}: a wait needs seconds to wait, or text to ask you before going on"
                )),
                (Some(n), None) if n == 0 || n > MAX_WAIT => self
                    .bad
                    .push(format!("{at}: seconds is 1 to {MAX_WAIT}, a week")),
                (Some(n), None) if n > INLINE_WAIT && self.parallel > 0 => self.bad.push(format!(
                    "{at}: a wait longer than {INLINE_WAIT} seconds pauses the run, which a parallel branch cannot do"
                )),
                (Some(_), None) => {}
                (None, Some(_)) if self.parallel > 0 => self.bad.push(format!(
                    "{at}: asking you pauses the run, which a parallel branch cannot do"
                )),
                (None, Some(_)) => refs.extend(template::find_refs(
                    s.approve.as_deref().unwrap_or_default(),
                )),
            },
            CODE => {
                let names = Self::names(vis, &[]);
                match s.script.as_deref() {
                    None => self.bad.push(format!("{at}: a code step needs a script")),
                    Some(src) => {
                        if let Err(why) = expr::check_script(&names, src) {
                            self.bad.push(format!("{at}: script: {why}"));
                        }
                    }
                }
            }
            FLOW => {
                match s.workflow.as_deref().map(str::trim) {
                    None | Some("") => self
                        .bad
                        .push(format!("{at}: a flow step needs the name of a workflow")),
                    Some(_) => {}
                }
                if let Some(given) = &s.inputs {
                    template::refs_in(&Value::Object(given.clone()), &mut refs);
                }
                if s.bind.as_deref().is_none_or(str::is_empty) {
                    self.bad.push(format!(
                        "{at}: a flow step needs a bind: what the workflow gives is only useful when something reads it"
                    ));
                }
            }
            SET => {
                let names = Self::names(vis, &[]);
                match &s.values {
                    None => self.bad.push(format!("{at}: a set step needs values")),
                    Some(v) if v.is_empty() => {
                        self.bad.push(format!("{at}: a set step needs values"));
                    }
                    Some(values) => {
                        for (name, src) in values {
                            if !name_ok(name, false) {
                                self.bad.push(format!("{at}: value name {name:?} must be letters, digits and underscores"));
                            }
                            self.expression(&at, &format!("value {name}"), Some(src), &names);
                        }
                    }
                }
                if s.bind.as_deref().is_none_or(str::is_empty) {
                    self.bad.push(format!(
                        "{at}: a set step needs a bind: its values are only useful when something reads them"
                    ));
                }
            }
            _ => {}
        }
        self.references(&at, &refs, vis);
        if let Some(b) = s.bind.as_deref().filter(|b| !b.is_empty()) {
            if !name_ok(b, false) || RESERVED.contains(&b) {
                self.bad.push(format!(
                    "{at}: bind {b:?} must be letters, digits and underscores, and not {}",
                    RESERVED.join(", ")
                ));
            } else if b == MESSAGE && matches!(self.def.trigger, Trigger::Message(_)) {
                self.bad.push(format!(
                    "{at}: bind {b:?} is the message that started the run; use another name"
                ));
            } else if !self.binds.insert(b.to_owned()) {
                self.bad.push(format!("{at}: another step binds {b:?}"));
            } else {
                vis.push(b.to_owned());
            }
        }
    }
}

/// Every structural problem in `def`, all at once, so one who fixes it gets the whole list.
pub fn validate(def: &Definition) -> Result<(), Vec<String>> {
    let mut check = Check {
        def,
        bad: Vec::new(),
        ids: BTreeSet::new(),
        binds: BTreeSet::new(),
        count: 0,
        parallel: 0,
    };
    for (name, input) in &def.inputs {
        if !name_ok(name, false) {
            check.bad.push(format!("input {name:?}: a name is letters, digits and underscores, starting with a letter or underscore"));
        }
        if !matches!(input.kind.as_str(), "string" | "number" | "boolean") {
            check.bad.push(format!(
                "input {name:?}: type {:?} is not string, number or boolean",
                input.kind
            ));
        } else if input
            .default
            .as_ref()
            .is_some_and(|d| !type_ok(d, &input.kind))
        {
            check.bad.push(format!(
                "input {name:?}: the default is not a {}",
                input.kind
            ));
        }
    }
    if def.is_script() {
        if !def.steps.is_empty() {
            check.bad.push("a script workflow has no steps".to_owned());
        }
        check.bad.extend(super::script::parse_problems(&def.script));
    } else if def.steps.is_empty() {
        check
            .bad
            .push("a workflow needs at least one step".to_owned());
    }
    let first = match &def.trigger {
        Trigger::Message(m) => {
            check.message_trigger(m);
            vec![MESSAGE.to_owned()]
        }
        _ => Vec::new(),
    };
    check.block(&def.steps, "", first, 0);
    if check.count > MAX_STEPS {
        check.bad.push(format!(
            "{} steps is more than the {MAX_STEPS} a workflow may have",
            check.count
        ));
    }
    if check.bad.is_empty() {
        Ok(())
    } else {
        Err(check.bad)
    }
}

/// Names in an expression, for telling what it reads. Words inside quotes count too, which only
/// makes a check that uses this more careful.
fn words(src: &str, out: &mut BTreeSet<String>) {
    let mut word = String::new();
    for c in src.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_alphanumeric() || c == '_' {
            word.push(c);
        } else {
            if word.starts_with(|f: char| f.is_ascii_alphabetic() || f == '_') {
                out.insert(std::mem::take(&mut word));
            }
            word.clear();
        }
    }
}

/// The names the steps of a loop body bind at any depth: inside an If's lists, a Switch's cases and
/// a Try's lists as well as at the top. Not inside a `parallel` step's branches, whose results
/// come back as the `parallel` step's own.
pub fn bound_in(steps: &[Step]) -> Vec<String> {
    fn walk(steps: &[Step], out: &mut Vec<String>) {
        for s in steps {
            if let Some(b) = s.bind.as_deref().filter(|b| !b.is_empty())
                && !out.iter().any(|o| o == b)
            {
                out.push(b.to_owned());
            }
            walk(&s.then, out);
            walk(&s.otherwise, out);
            for c in &s.cases {
                walk(&c.steps, out);
            }
            walk(&s.default, out);
            walk(&s.steps, out);
            walk(&s.catch, out);
        }
    }
    let mut out = Vec::new();
    walk(steps, &mut out);
    out
}

/// What a step's own fields read: the first name of each `{{path}}`, and every name in an
/// expression. Steps inside it are not looked into.
pub fn reads(s: &Step) -> BTreeSet<String> {
    let mut refs = Vec::new();
    for given in [&s.args, &s.inputs].into_iter().flatten() {
        template::refs_in(&Value::Object(given.clone()), &mut refs);
    }
    for t in [&s.instruction, &s.input, &s.approve].into_iter().flatten() {
        refs.extend(template::find_refs(t));
    }
    let mut out = BTreeSet::new();
    for r in refs {
        if r.expr {
            words(&r.path, &mut out);
        } else if let Some(root) = r.path.split('.').next() {
            out.insert(root.to_owned());
        }
    }
    for e in [&s.cond, &s.on, &s.over, &s.collect].into_iter().flatten() {
        words(e, &mut out);
    }
    for c in &s.cases {
        words(&c.when, &mut out);
    }
    for e in s.values.iter().flat_map(|v| v.values()) {
        words(e, &mut out);
    }
    if let Some(script) = &s.script {
        words(script, &mut out);
    }
    out
}

/// The workflows a definition runs, by the name each step gives, without repeats.
pub fn flows_used(def: &Definition) -> Vec<String> {
    if def.is_script() {
        return super::script::uses(&def.script).flows;
    }
    let mut seen: Vec<String> = Vec::new();
    each_step(&def.steps, &mut |s| {
        if s.kind == FLOW
            && let Some(w) = s
                .workflow
                .as_deref()
                .map(str::trim)
                .filter(|w| !w.is_empty())
            && !seen.iter().any(|x| x.eq_ignore_ascii_case(w))
        {
            seen.push(w.to_owned());
        }
    });
    seen
}

/// The tools a definition calls, without repeats.
pub fn tools_used(def: &Definition) -> Vec<String> {
    if def.is_script() {
        return super::script::uses(&def.script).tools;
    }
    let mut seen = Vec::new();
    each_step(&def.steps, &mut |s| {
        if let Some(t) = &s.tool
            && !seen.contains(t)
        {
            seen.push(t.clone());
        }
    });
    seen
}

fn short(t: &str) -> String {
    let line = t.lines().next().unwrap_or_default();
    let (cut, more) = crate::runs::clip(line, 90);
    if more || t.lines().count() > 1 {
        format!("{cut}…")
    } else {
        cut
    }
}

/// A step as one line a person can read: what it does and to what.
pub fn describe(s: &Step) -> String {
    let text = |o: &Option<String>| short(o.as_deref().unwrap_or_default());
    match s.kind.as_str() {
        TOOL => {
            let tool = s.tool.as_deref().unwrap_or("?");
            let arg = |k: &str| {
                s.args
                    .as_ref()
                    .and_then(|a| a.get(k))
                    .map(template::as_text)
            };
            let what = match tool {
                "shell" => arg("command").map(|c| format!("`{}`", short(&c))),
                crate::web::NAME => arg("url"),
                crate::tools::DELEGATE => match (arg("agent"), arg("task")) {
                    (Some(who), Some(task)) => Some(format!("{who}: {}", short(&task))),
                    (who, _) => who,
                },
                _ => arg("path"),
            };
            match what {
                Some(w) => format!("{tool}: {w}"),
                None => tool.to_owned(),
            }
        }
        GENERATE => format!("Write: {}", text(&s.instruction)),
        DECIDE => format!("Decide: {} ({})", text(&s.question), s.options.join(" / ")),
        IF => format!("If {}", text(&s.cond)),
        SWITCH => format!("Switch on {}", text(&s.on)),
        FOR_EACH => format!("For each {} in {}", s.item_name(), text(&s.over)),
        WHILE => format!(
            "Repeat while {} (at most {} rounds)",
            text(&s.cond),
            s.max.unwrap_or(DEFAULT_ROUNDS)
        ),
        TRY => match (s.retries.unwrap_or(0), s.catch.is_empty()) {
            (0, true) => "Try".to_owned(),
            (0, false) => "Try, and handle a failure".to_owned(),
            (n, true) => format!("Try, again up to {n} times"),
            (n, false) => format!("Try, again up to {n} times, then handle a failure"),
        },
        FLOW => format!("Run the workflow {}", text(&s.workflow)),
        CODE => format!("Script: {}", text(&s.script)),
        PARALLEL => format!(
            "At once: {}",
            s.branches
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        WAIT => match s.seconds {
            Some(n) => format!("Wait {}", super::pause::span(n)),
            None => format!("Wait for your approval: {}", text(&s.approve)),
        },
        SET => format!(
            "Set {}",
            s.values
                .as_ref()
                .map(|v| v.keys().cloned().collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        ),
        other => other.to_owned(),
    }
}

/// What a `{{name}}` in a step's text stands for, as a person would say it: `‹folder›`, not
/// `{{inputs.folder}}`.
fn readable(t: &str) -> String {
    let mut out = String::new();
    let mut rest = t;
    while let Some((before, after)) = rest.split_once("{{") {
        out.push_str(before);
        match after.split_once("}}") {
            Some((name, tail)) => {
                out.push('‹');
                out.push_str(&words_for(name.trim().trim_start_matches('=').trim()));
                out.push('›');
                rest = tail;
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A name of a result as words: `inputs.folder` is `folder`, `files.stdout` is `files output`.
fn words_for(name: &str) -> String {
    let name = name.strip_prefix("inputs.").unwrap_or(name);
    if let Some(n) = name.strip_suffix(".stdout") {
        format!("{n} output")
    } else if let Some(n) = name.strip_suffix(".exit_code") {
        format!("{n} exit code")
    } else {
        name.to_owned()
    }
}

/// A condition as it is said: "files output contains "pdf"".
fn say_cond(src: &str) -> String {
    match super::cond::parse(src) {
        Some((left, op, right)) => {
            let left = words_for(&left);
            if op.takes_value() {
                let value = if right.parse::<f64>().is_ok() || right == "true" || right == "false" {
                    right
                } else {
                    format!("\"{}\"", short(&right))
                };
                format!("{left} {} {value}", op.label())
            } else {
                format!("{left} {}", op.label())
            }
        }
        None => short(src),
    }
}

/// A step as a short sentence, for the boxes of the graph and the lists of results: what it does,
/// in words, with none of the plumbing.
pub fn plain(s: &Step) -> String {
    let text = |o: &Option<String>| readable(&short(o.as_deref().unwrap_or_default()));
    match s.kind.as_str() {
        TOOL => {
            let tool = s.tool.as_deref().unwrap_or("?");
            let arg = |k: &str| {
                s.args
                    .as_ref()
                    .and_then(|a| a.get(k))
                    .map(|v| readable(&short(&template::as_text(v))))
            };
            let with = |verb: &str, what: Option<String>| match what {
                Some(w) => format!("{verb} {w}"),
                None => verb.to_owned(),
            };
            match tool {
                "shell" => with("Run", arg("command")),
                crate::web::NAME => with("Fetch", arg("url")),
                crate::files::READ => with("Read", arg("path")),
                crate::files::WRITE => with("Write the file", arg("path")),
                crate::files::EDIT => with("Edit the file", arg("path")),
                crate::tools::DELEGATE => match (arg("agent"), arg("task")) {
                    (Some(who), Some(task)) => format!("Hand to {who}: {task}"),
                    (Some(who), None) => format!("Hand a task to {who}"),
                    _ => "Hand a task to a teammate".to_owned(),
                },
                other => format!("Use {}", other.rsplit("__").next().unwrap_or(other)),
            }
        }
        GENERATE => format!("Ask the AI: {}", text(&s.instruction)),
        DECIDE => format!("Ask the AI to choose: {}", text(&s.question)),
        IF => format!("If {}", say_cond(s.cond.as_deref().unwrap_or_default())),
        SWITCH => format!("Switch on {}", words_for(s.on.as_deref().unwrap_or("?"))),
        FOR_EACH => format!("Loop over each {}", s.item_name()),
        WHILE => format!(
            "Repeat while {}",
            say_cond(s.cond.as_deref().unwrap_or_default())
        ),
        TRY => match (s.retries.unwrap_or(0), s.catch.is_empty()) {
            (0, true) => "Try".to_owned(),
            (0, false) => "Try, and handle a failure".to_owned(),
            (n, true) => format!("Retry up to {n} times if it fails"),
            (n, false) => format!("Retry up to {n} times, then handle a failure"),
        },
        FLOW => format!("Run the workflow {}", text(&s.workflow)),
        CODE => "Run a script".to_owned(),
        PARALLEL => format!(
            "At once: {}",
            s.branches
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        WAIT => match s.seconds {
            Some(n) => format!("Wait {}", super::pause::span(n)),
            None => format!("Ask me first: {}", text(&s.approve)),
        },
        SET => format!(
            "Remember {}",
            s.values
                .as_ref()
                .map(|v| v.keys().cloned().collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        ),
        other => other.to_owned(),
    }
}

/// One line of a workflow laid out as it nests: how deep, where it is (the path a run's step
/// log uses, or a branch's), and what to say.
#[cfg(test)]
#[derive(Clone, PartialEq, Debug)]
pub struct Row {
    pub depth: usize,
    pub path: String,
    pub label: String,
}

/// The steps as an outline, with a line for each branch of an `if` or `switch`.
#[cfg(test)]
pub fn outline(steps: &[Step]) -> Vec<Row> {
    fn walk(steps: &[Step], block: &str, depth: usize, out: &mut Vec<Row>) {
        for (i, s) in steps.iter().enumerate() {
            let path = child(block, i);
            out.push(Row {
                depth,
                path: path.clone(),
                label: describe(s),
            });
            let mut part = |name: &str, label: String, inner: &[Step]| {
                let at = branch(&path, name);
                out.push(Row {
                    depth: depth + 1,
                    path: at.clone(),
                    label,
                });
                walk(inner, &at, depth + 2, out);
            };
            match s.kind.as_str() {
                IF => {
                    part("then", "then".to_owned(), &s.then);
                    if !s.otherwise.is_empty() {
                        part("else", "otherwise".to_owned(), &s.otherwise);
                    }
                }
                SWITCH => {
                    for (n, c) in s.cases.iter().enumerate() {
                        part(
                            &case_branch(n),
                            format!("when {}", short(&c.when)),
                            &c.steps,
                        );
                    }
                    if !s.default.is_empty() {
                        part("default", "otherwise".to_owned(), &s.default);
                    }
                }
                FOR_EACH | WHILE => walk(&s.steps, &branch(&path, "body"), depth + 1, out),
                PARALLEL => {
                    for b in &s.branches {
                        part(&b.name, format!("branch {}", b.name), &b.steps);
                    }
                }
                TRY => {
                    part("body", "try".to_owned(), &s.steps);
                    if !s.catch.is_empty() {
                        part("catch", "on failure".to_owned(), &s.catch);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(steps, "", 0, &mut out);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn def(v: Value) -> Definition {
        serde_json::from_value(v).unwrap()
    }

    fn problems(v: Value) -> String {
        validate(&def(v)).unwrap_err().join("\n")
    }

    #[test]
    fn reply_fields_belong_to_an_ai_step_or_a_waited_for_agent() {
        let step = |v: Value| serde_json::from_value::<Definition>(json!({"steps": [v]})).unwrap();
        let reply = json!([{"name": "total", "kind": "number"}]);
        let agent = |background: bool| {
            step(
                json!({"id": "a", "kind": "tool", "tool": "delegate", "reply": reply,
                        "args": {"agent": "Ann", "task": "t", "background": background}}),
            )
        };
        assert!(validate(&agent(false)).is_ok());
        let why = validate(&agent(true)).unwrap_err().join(" ");
        assert!(why.contains("never waited for"), "{why}");
        let shell = step(json!({"id": "s", "kind": "tool", "tool": "shell",
                                "args": {"command": "ls"}, "reply": reply}));
        let why = validate(&shell).unwrap_err().join(" ");
        assert!(why.contains("only an AI step or Ask an agent"), "{why}");
    }

    #[test]
    fn a_script_writes_reply_fields_as_a_map() {
        let map = |v: Value| fields_of_map(v.as_object().unwrap());
        let got = map(json!({"n": "number", "due": "text?", "p": ["low", "high"]})).unwrap();
        let by = |n: &str| got.iter().find(|f| f.name == n).unwrap();
        assert_eq!((by("n").kind, by("n").optional), (FieldKind::Number, false));
        assert_eq!(
            (by("due").kind, by("due").optional),
            (FieldKind::Text, true)
        );
        assert_eq!(by("p").kind, FieldKind::Choice);
        assert_eq!(by("p").options, ["low", "high"]);
        assert!(map(json!({"x": "date"})).unwrap_err().contains("yes_no"));
        assert!(
            map(json!({"x": ["a", "A"]}))
                .unwrap_err()
                .contains("different")
        );
        assert!(map(json!({"x": 3})).is_err());
        let back = fields_of_map(&map_of_fields(&got)).unwrap();
        assert_eq!(back, got);
    }

    #[test]
    fn a_message_trigger_reads_back_as_written_and_a_newer_trigger_is_kept() {
        let d: Definition = serde_json::from_value(json!({
            "steps": [{"id": "s", "kind": "tool", "tool": "shell",
                       "args": {"command": "echo {{message.text}}"}}],
            "trigger": {"message": {"channel": "slack", "from": "anyone", "heard": "all",
                                    "chats": ["C1"], "when": "message.text.len() > 3"}}
        }))
        .unwrap();
        let Trigger::Message(m) = &d.trigger else {
            panic!("{:?}", d.trigger)
        };
        assert_eq!(
            (m.from, m.heard, m.reply),
            (Senders::Anyone, Heard::All, true)
        );
        assert!(validate(&d).is_ok(), "{:?}", validate(&d));
        let back: Definition = serde_json::from_value(serde_json::to_value(&d).unwrap()).unwrap();
        assert_eq!(back, d);

        let newer = json!({"webhook": {"path": "/x"}});
        let d2: Definition = serde_json::from_value(json!({
            "steps": [{"id": "s", "kind": "code", "script": "1"}], "trigger": newer
        }))
        .unwrap();
        assert_eq!(d2.trigger, Trigger::Newer(newer.clone()));
        assert_eq!(serde_json::to_value(&d2).unwrap()["trigger"], newer);
    }

    #[test]
    fn only_a_message_trigger_gives_message_and_then_no_step_may_bind_it() {
        let with = |trigger: Value, bind: &str| {
            serde_json::from_value::<Definition>(json!({
                "steps": [
                    {"id": "a", "kind": "code", "script": "1", "bind": bind},
                    {"id": "s", "kind": "tool", "tool": "shell",
                     "args": {"command": "echo {{message.text}}"}}
                ],
                "trigger": trigger
            }))
            .unwrap()
        };
        let msg = json!({"message": {"channel": "telegram"}});
        assert!(validate(&with(msg.clone(), "n")).is_ok());
        let why = validate(&with(json!("manual"), "n")).unwrap_err().join(" ");
        assert!(why.contains("no earlier step binds"), "{why}");
        let why = validate(&with(msg, "message")).unwrap_err().join(" ");
        assert!(why.contains("started the run"), "{why}");
        // Without the trigger, `message` is a name like any other.
        assert!(
            validate(
                &serde_json::from_value::<Definition>(json!({"steps": [
                    {"id": "a", "kind": "code", "script": "1", "bind": "message"}
                ]}))
                .unwrap()
            )
            .is_ok()
        );
        let bad = with(
            json!({"message": {"channel": "irc", "when": "message.("}}),
            "n",
        );
        let why = validate(&bad).unwrap_err().join(" ");
        assert!(
            why.contains("\"irc\" is not a channel") && why.contains("when"),
            "{why}"
        );
    }

    #[test]
    fn a_choice_field_needs_distinct_options() {
        let with = |options: Value| {
            serde_json::from_value::<Definition>(json!({"steps": [
                {"id": "g", "kind": "generate", "instruction": "x",
                 "reply": [{"name": "p", "kind": "choice", "options": options}]}
            ]}))
            .unwrap()
        };
        assert!(validate(&with(json!(["a", "b"]))).is_ok());
        for bad in [json!([]), json!(["a", " A"]), json!(["a", ""])] {
            let why = validate(&with(bad.clone())).unwrap_err().join(" ");
            assert!(why.contains("different options"), "{bad}: {why}");
        }
    }

    #[test]
    fn a_good_definition_passes_and_round_trips_through_json() {
        let d = def(json!({
            "inputs": {"folder": {"type": "string", "default": "notes"}},
            "steps": [
                {"id": "list", "kind": "tool", "tool": "shell", "args": {"command": "ls {{inputs.folder}}"}, "bind": "files"},
                {"id": "pick", "kind": "decide", "question": "Any files?", "options": ["yes", "no"], "input": "{{files.stdout}}", "bind": "any"},
                {"id": "say", "kind": "generate", "instruction": "Summarise {{files.stdout}} given {{any}}"}
            ],
            "success": "A summary was written."
        }));
        assert_eq!(validate(&d), Ok(()));
        let again: Definition = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        assert_eq!(again, d);
        assert_eq!(tools_used(&d), ["shell"]);
        assert_eq!(describe(&d.steps[0]), "shell: `ls {{inputs.folder}}`");
        assert!(describe(&d.steps[1]).starts_with("Decide: Any files? (yes / no)"));
    }

    #[test]
    fn a_tool_step_without_a_required_argument_is_refused() {
        let p = problems(json!({"steps": [
            {"id": "f", "kind": "tool", "tool": "extract_fields", "args": {"content": "x"}},
            {"id": "w", "kind": "tool", "tool": "web_fetch", "args": {"url": " "}},
            {"id": "ok", "kind": "tool", "tool": "web_fetch", "args": {"url": "{{inputs.u}}"}}
        ], "inputs": {"u": {"type": "string"}}}));
        assert_eq!(
            p,
            "step 1 (\"f\"): extract_fields needs `fields`\nstep 2 (\"w\"): web_fetch needs `url`"
        );
    }

    #[test]
    fn every_problem_is_listed_at_once() {
        let p = problems(json!({
            "inputs": {"bad name": {"type": "date"}, "n": {"type": "number", "default": "x"}},
            "steps": [
                {"id": "1bad", "kind": "tool", "tool": "rm_rf"},
                {"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "{{ghost}} {{inputs.zzz}}"}, "bind": "r"},
                {"id": "a", "kind": "generate", "instruction": "", "bind": "r"},
                {"id": "d", "kind": "decide", "question": "Is {{r}}?", "options": ["only"], "input": "{{r}}"},
                {"id": "x", "kind": "foreach"},
                {"id": "ask", "kind": "tool", "tool": "ask_user_question"}
            ]
        }));
        for expected in [
            "bad name",
            "type \"date\"",
            "default is not a number",
            "1bad",
            "not a tool a workflow can use",
            "refers to \"ghost\"",
            "input that is not declared",
            "another step has this id",
            "needs an instruction",
            "another step binds \"r\"",
            "fixed text",
            "2 to 20 options",
            "needs a bind",
            "not a step kind",
            "\"ask_user_question\" is not a tool",
        ] {
            assert!(p.contains(expected), "missing {expected:?} in:\n{p}");
        }
        assert!(problems(json!({"steps": []})).contains("at least one step"));
    }

    #[test]
    fn a_field_that_belongs_to_another_kind_is_refused_and_a_reference_may_only_look_back() {
        let p = problems(json!({"steps": [
            {"id": "a", "kind": "generate", "instruction": "x {{later}}", "tool": "shell"},
            {"id": "b", "kind": "tool", "tool": "shell", "instruction": "x", "bind": "later"}
        ]}));
        assert!(p.contains("a generate step has no tool"), "{p}");
        assert!(p.contains("a tool step has no instruction"), "{p}");
        assert!(p.contains("no earlier step binds"), "{p}");
    }

    fn tree() -> Value {
        json!({
            "inputs": {"folder": {"type": "string", "default": "notes"}},
            "steps": [
                {"id": "ls", "kind": "tool", "tool": "shell", "args": {"command": "ls {{inputs.folder}}"}, "bind": "files"},
                {"id": "any", "kind": "if", "cond": "files.exit_code == 0",
                 "then": [{"id": "each", "kind": "for_each", "over": "files.stdout.split(\"\\n\")", "as": "name",
                           "steps": [{"id": "show", "kind": "tool", "tool": "shell", "args": {"command": "echo {{name}} {{index}}"}}]}],
                 "else": [{"id": "none", "kind": "generate", "instruction": "Say {{files.stdout}} is empty"}]},
                {"id": "pick", "kind": "switch", "on": "inputs.folder",
                 "cases": [{"when": "\"notes\"", "steps": [{"id": "n", "kind": "set", "values": {"a": "1"}, "bind": "made"}]}],
                 "default": [{"id": "d", "kind": "set", "values": {"a": "2"}, "bind": "other"}]},
                {"id": "wait", "kind": "while", "cond": "poll.exit_code != 0 && index < 3", "max": 5,
                 "steps": [{"id": "tick", "kind": "tool", "tool": "shell", "args": {"command": "check"}, "bind": "poll"}]}
            ]
        })
    }

    #[test]
    fn containers_validate_round_trip_and_show_as_an_outline() {
        let d = def(tree());
        assert_eq!(validate(&d), Ok(()));
        let again: Definition = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        assert_eq!(again, d);
        assert_eq!(tools_used(&d), ["shell"]);
        let rows: Vec<(usize, String, String)> = outline(&d.steps)
            .into_iter()
            .map(|r| (r.depth, r.path, r.label))
            .collect();
        let labels: Vec<&str> = rows.iter().map(|r| r.2.as_str()).collect();
        assert_eq!(labels[1], "If files.exit_code == 0");
        assert_eq!(labels[2], "then");
        assert!(
            labels[3].starts_with("For each name in files.stdout.split"),
            "{labels:?}"
        );
        assert!(rows.iter().any(|r| r.1 == "1.then.0.body.0" && r.0 == 3));
        assert!(
            rows.iter()
                .any(|r| r.1 == "2.case0" && r.2 == "when \"notes\"")
        );
        assert!(
            rows.iter()
                .any(|r| r.1 == "2.default" && r.2 == "otherwise")
        );
    }

    #[test]
    fn what_a_body_binds_stays_inside_it_and_a_container_bind_comes_out() {
        let mut v = tree();
        v["steps"][1]["bind"] = json!("chosen");
        v["steps"].as_array_mut().unwrap().push(json!(
            {"id": "after", "kind": "generate", "instruction": "{{chosen}} and {{made}}"}
        ));
        let p = problems(v);
        assert!(p.contains("refers to \"made\""), "{p}");
        assert!(!p.contains("refers to \"chosen\""), "{p}");
        // A body sees what came before it, and an item only inside its own loop.
        let p = problems(json!({"steps": [
            {"id": "l", "kind": "for_each", "over": "[1]", "steps": [
                {"id": "a", "kind": "generate", "instruction": "{{item}}"}]},
            {"id": "b", "kind": "generate", "instruction": "{{item}}"}
        ]}));
        assert!(
            p.contains("step 2 (\"b\")") && p.contains("refers to \"item\""),
            "{p}"
        );
        assert!(!p.contains("step 1.1"), "{p}");
    }

    #[test]
    fn a_loops_collect_may_read_its_item_index_and_what_its_body_made_and_nothing_else() {
        let each = |collect: &str| {
            validate(&def(json!({"steps": [
                {"id": "f", "kind": "for_each", "over": "[1, 2]", "as": "n", "collect": collect,
                 "steps": [{"id": "m", "kind": "set", "values": {"v": "n"}, "bind": "made"}]}
            ]})))
        };
        assert!(each("made.v + n + index").is_ok());
        assert!(each("").is_ok(), "empty means what the last step gave");
        let inner = |collect: &str| {
            validate(&def(json!({"steps": [
                {"id": "f", "kind": "for_each", "over": "[1]", "collect": collect,
                 "steps": [{"id": "i", "kind": "if", "cond": "true",
                    "then": [{"id": "m", "kind": "set", "values": {"v": "1"}, "bind": "deep"}],
                    "else": []}]}
            ]})))
        };
        assert!(inner("deep").is_ok(), "what a list inside the body bound");
        assert!(inner("other").is_err());
        let p = each("nope + 1").unwrap_err().join("\n");
        assert!(p.contains("collect \"nope + 1\""), "{p}");
        assert!(
            validate(&def(json!({"steps": [
                {"id": "w", "kind": "while", "cond": "false", "collect": "made.v + index",
                 "steps": [{"id": "m", "kind": "set", "values": {"v": "1"}, "bind": "made"}]}
            ]})))
            .is_ok()
        );
        let p = problems(json!({"steps": [
            {"id": "t", "kind": "tool", "tool": "shell", "collect": "1"}
        ]}));
        assert!(p.contains("a tool step has no collect"), "{p}");
    }

    #[test]
    fn every_container_problem_is_listed_with_where_it_is() {
        let p = problems(json!({"steps": [
            {"id": "i", "kind": "if", "cond": "nope > 1", "then": []},
            {"id": "s", "kind": "switch", "on": "1 +", "cases": []},
            {"id": "f", "kind": "for_each", "as": "inputs", "on_error": "shrug", "steps": []},
            {"id": "w", "kind": "while", "cond": "true", "max": 5000,
             "steps": [{"id": "x", "kind": "generate", "instruction": "x", "cond": "true"}]},
            {"id": "t", "kind": "set"},
            {"id": "g", "kind": "tool", "tool": "shell", "cond": "true"}
        ]}));
        for expected in [
            "step 1 (\"i\"): cond \"nope > 1\"",
            "needs at least one step inside",
            "step 2 (\"s\"): on \"1 +\"",
            "a switch needs 1 to 20 cases",
            "item name \"inputs\"",
            "on_error is stop or continue",
            "max is 1 to 1000 rounds",
            "step 4.1 (\"x\"): a generate step has no cond",
            "a set step needs values",
            "a tool step has no cond",
        ] {
            assert!(p.contains(expected), "missing {expected:?} in:\n{p}");
        }
    }

    #[test]
    fn nesting_and_size_are_capped() {
        let mut inner = json!({"id": "leaf", "kind": "generate", "instruction": "x"});
        for n in 0..6 {
            inner = json!({"id": format!("c{n}"), "kind": "if", "cond": "true", "then": [inner]});
        }
        let p = problems(json!({"steps": [inner]}));
        assert!(p.contains("more than 5 deep"), "{p}");
        let many: Vec<Value> = (0..51)
            .map(|n| json!({"id": format!("s{n}"), "kind": "generate", "instruction": "x"}))
            .collect();
        assert!(problems(json!({"steps": many})).contains("51 steps is more than the 50"));
    }

    #[test]
    fn an_old_linear_definition_reads_and_writes_exactly_as_before() {
        let text = r#"{"inputs":{"n":{"type":"number","default":2}},"steps":[{"id":"a","kind":"tool","bind":"r","tool":"shell","args":{"command":"ls"}},{"id":"b","kind":"generate","instruction":"say {{r}}"}],"success":"done"}"#;
        let d: Definition = serde_json::from_str(text).unwrap();
        assert_eq!(validate(&d), Ok(()));
        assert_eq!(serde_json::to_string(&d).unwrap(), text);
    }

    #[test]
    fn a_flow_step_needs_a_workflow_and_a_bind_and_its_inputs_may_only_look_back() {
        let ok = def(json!({"steps": [
            {"id": "a", "kind": "set", "bind": "x", "values": {"v": "1"}},
            {"id": "f", "kind": "flow", "workflow": "Other", "bind": "r", "inputs": {"n": "{{x.v}}"}}
        ]}));
        assert_eq!(validate(&ok), Ok(()));
        assert_eq!(flows_used(&ok), ["Other"]);
        assert_eq!(describe(&ok.steps[1]), "Run the workflow Other");
        let why = problems(json!({"steps": [
            {"id": "f", "kind": "flow", "inputs": {"n": "{{later}}"}},
            {"id": "b", "kind": "set", "bind": "later", "values": {"v": "1"}}
        ]}));
        for expected in ["needs the name of a workflow", "needs a bind", "later"] {
            assert!(why.contains(expected), "missing {expected:?} in {why}");
        }
        let why = problems(json!({"steps": [
            {"id": "f", "kind": "flow", "workflow": "W", "bind": "r", "cond": "true"}
        ]}));
        assert!(why.contains("a flow step has no cond"), "{why}");
    }

    #[test]
    fn handing_a_task_over_names_a_team_member_in_fixed_text_and_says_what_to_do() {
        let ok = def(json!({"steps": [
            {"id": "a", "kind": "tool", "tool": "delegate", "bind": "r",
             "args": {"agent": "Ann", "task": "Do {{inputs.x}}"}}
        ], "inputs": {"x": {"type": "string"}}}));
        assert_eq!(validate(&ok), Ok(()));
        assert_eq!(describe(&ok.steps[0]), "delegate: Ann: Do {{inputs.x}}");
        let why = problems(json!({"steps": [
            {"id": "a", "kind": "tool", "tool": "delegate", "args": {"agent": "{{inputs.x}}"}}
        ], "inputs": {"x": {"type": "string"}}}));
        assert!(
            why.contains("fixed text") && why.contains("needs `task`"),
            "{why}"
        );
    }

    #[test]
    fn a_code_step_needs_a_script_that_reads_and_names_only_what_is_in_sight() {
        let ok = def(json!({"steps": [
            {"id": "a", "kind": "set", "bind": "x", "values": {"v": "1"}},
            {"id": "c", "kind": "code", "bind": "r", "script": "let y = x.v + 1; y"}
        ]}));
        assert_eq!(validate(&ok), Ok(()));
        assert_eq!(describe(&ok.steps[1]), "Script: let y = x.v + 1; y");
        let why = problems(json!({"steps": [
            {"id": "c", "kind": "code", "script": "later + 1"},
            {"id": "d", "kind": "code", "script": "let = "},
            {"id": "e", "kind": "code"},
            {"id": "b", "kind": "set", "bind": "later", "values": {"v": "1"}}
        ]}));
        for expected in ["later", "script:", "needs a script"] {
            assert!(why.contains(expected), "missing {expected:?} in {why}");
        }
    }

    #[test]
    fn a_wait_is_a_delay_or_an_approval_with_text_that_may_only_look_back() {
        let ok = def(json!({"steps": [
            {"id": "a", "kind": "set", "bind": "x", "values": {"v": "1"}},
            {"id": "ask", "kind": "wait", "approve": "Go on with {{x.v}}?"},
            {"id": "nap", "kind": "wait", "seconds": 90}
        ]}));
        assert_eq!(validate(&ok), Ok(()));
        assert_eq!(
            describe(&ok.steps[1]),
            "Wait for your approval: Go on with {{x.v}}?"
        );
        assert_eq!(describe(&ok.steps[2]), "Wait 90 seconds");
        let why = problems(json!({"steps": [
            {"id": "a", "kind": "wait"},
            {"id": "b", "kind": "wait", "seconds": 5, "approve": "ok?"},
            {"id": "c", "kind": "wait", "seconds": 0},
            {"id": "d", "kind": "wait", "seconds": 700000},
            {"id": "e", "kind": "wait", "approve": "{{later}}?"},
            {"id": "f", "kind": "set", "bind": "later", "values": {"v": "1"}}
        ]}));
        for expected in [
            "a delay or an approval",
            "needs seconds",
            "1 to 604800",
            "later",
        ] {
            assert!(why.contains(expected), "missing {expected:?} in {why}");
        }
    }

    #[test]
    fn a_step_is_said_as_a_sentence_with_its_values_in_words() {
        let d: Definition = serde_json::from_value(json!({"steps": [
            {"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "ls {{inputs.folder}}"}},
            {"id": "b", "kind": "tool", "tool": "web_fetch", "args": {"url": "https://x.test"}},
            {"id": "c", "kind": "if", "cond": "files.stdout.trimmed().contains(\"pdf\")",
             "then": [{"id": "t", "kind": "tool", "tool": "shell", "args": {"command": "x"}}]},
            {"id": "d", "kind": "if", "cond": "a > 1 && b", "then": [{"id": "u", "kind": "tool", "tool": "shell", "args": {"command": "x"}}]},
            {"id": "e", "kind": "generate", "instruction": "Say {{files.stdout}} please"},
            {"id": "f", "kind": "for_each", "over": "[1]", "as": "name", "steps": [{"id": "g", "kind": "tool", "tool": "shell", "args": {"command": "x"}}]},
            {"id": "h", "kind": "wait", "approve": "Send it?"}
        ]})).unwrap();
        let said: Vec<String> = d.steps.iter().map(plain).collect();
        assert_eq!(said[0], "Run ls ‹folder›");
        assert_eq!(said[1], "Fetch https://x.test");
        assert_eq!(said[2], "If files output contains \"pdf\"");
        assert_eq!(
            said[3], "If a > 1 && b",
            "what is not of that shape is as written"
        );
        assert_eq!(said[4], "Ask the AI: Say ‹files output› please");
        assert_eq!(said[5], "Loop over each name");
        assert_eq!(said[6], "Ask me first: Send it?");
    }
}
