//! The workflow editor's state: a [`Definition`] as the text boxes and lists a person edits, and
//! back. Nothing here draws; `ui/workflows.rs` shows it. Turning it back into a definition says what
//! is wrong in words, so the screen can list the problems beside the steps.

use std::collections::BTreeMap;

use rune::TextEdit;
use serde_json::{Map, Value};

use super::cond::{self, Op};
use super::definition::{
    Branch, CODE, CONTINUE, Case, DECIDE, Definition, FLOW, FOR_EACH, Field, FieldKind, GENERATE,
    IF, Input, MESSAGE_CHANNELS, MessageTrigger, PARALLEL, SET, STEP_TOOLS, SWITCH, Step, TOOL,
    TRY, Trigger, WAIT, WHILE, each_step, plain, retried_alone, validate,
};
use super::{Published, Saved};
use crate::schedules::form::TimingForm;

/// How a text box is checked and what can be put into it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refs {
    /// Plain text.
    None,
    /// Text that may hold `{{name}}` and `{{= expression}}`.
    Braces,
    /// An expression: a name goes in as it is.
    Bare,
}

/// One text box of a kind of step.
#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    /// Lines tall; one is a single-line box.
    pub lines: usize,
    pub refs: Refs,
}

const fn spec(
    key: &'static str,
    label: &'static str,
    hint: &'static str,
    lines: usize,
    refs: Refs,
) -> Spec {
    Spec {
        key,
        label,
        hint,
        lines,
        refs,
    }
}

const RETRIES: Spec = spec("retries", "Try again this many times", "0", 1, Refs::None);
const BACKOFF: Spec = spec(
    "backoff_ms",
    "Wait between tries (milliseconds)",
    "0",
    1,
    Refs::None,
);
/// Every kind has it, last.
const NOTES: Spec = spec(
    "notes",
    "Notes",
    "Why this step is here, for whoever reads the workflow",
    2,
    Refs::None,
);

/// A tool step's other boxes come from the tool's own arguments: see [`params_of`].
static TOOL_BOXES: [Spec; 3] = [RETRIES, BACKOFF, NOTES];
static GENERATE_BOXES: [Spec; 4] = [
    spec(
        "instruction",
        "Instruction",
        "What to write, with {{name}} for values",
        3,
        Refs::Braces,
    ),
    RETRIES,
    BACKOFF,
    NOTES,
];
static DECIDE_BOXES: [Spec; 6] = [
    spec("question", "Question", "A fixed question", 1, Refs::None),
    spec("options", "Options, one per line", "yes\nno", 3, Refs::None),
    spec("input", "What to judge", "{{name}}", 1, Refs::Braces),
    RETRIES,
    BACKOFF,
    NOTES,
];
static IF_BOXES: [Spec; 2] = [
    spec("cond", "Condition", "files.exit_code == 0", 1, Refs::Bare),
    NOTES,
];
static SWITCH_BOXES: [Spec; 2] = [spec("on", "Switch on", "inputs.kind", 1, Refs::Bare), NOTES];
static FOR_EACH_BOXES: [Spec; 4] = [
    spec("over", "Go over", "files.stdout.lines()", 1, Refs::Bare),
    spec("as", "Call each item", "item", 1, Refs::None),
    spec(
        "collect",
        "Result of each round (empty: what its last step gave)",
        "summary.text",
        1,
        Refs::Bare,
    ),
    NOTES,
];
static WHILE_BOXES: [Spec; 4] = [
    spec(
        "cond",
        "Repeat while",
        "poll.stdout != \"ready\"",
        1,
        Refs::Bare,
    ),
    spec("max", "At most this many rounds", "100", 1, Refs::None),
    spec(
        "collect",
        "Result of each round (empty: what its last step gave)",
        "poll.stdout",
        1,
        Refs::Bare,
    ),
    NOTES,
];
static SET_BOXES: [Spec; 2] = [
    spec(
        "values",
        "Values, one per line: name = expression",
        "total = inputs.a + inputs.b",
        3,
        Refs::Bare,
    ),
    NOTES,
];

static TRY_BOXES: [Spec; 3] = [RETRIES, BACKOFF, NOTES];
static PARALLEL_BOXES: [Spec; 1] = [NOTES];

static FLOW_BOXES: [Spec; 3] = [
    spec(
        "workflow",
        "Workflow to run",
        "Weekly report",
        1,
        Refs::None,
    ),
    spec(
        "inputs",
        "What to give it (JSON)",
        r#"{"folder": "{{inputs.folder}}"}"#,
        3,
        Refs::Braces,
    ),
    NOTES,
];

static CODE_BOXES: [Spec; 4] = [
    spec(
        "script",
        "Script (its last value is the result)",
        "let total = 0;\nfor n in files.stdout.lines() { total += n.len(); }\ntotal",
        8,
        Refs::Bare,
    ),
    RETRIES,
    BACKOFF,
    NOTES,
];

static WAIT_BOXES: [Spec; 3] = [
    spec(
        "seconds",
        "Wait this many seconds (a long wait is saved, and the run goes on when it is over)",
        "3600",
        1,
        Refs::None,
    ),
    spec(
        "approve",
        "Or ask you first (shown with Approve and Decline)",
        "Send the report to {{inputs.who}}?",
        2,
        Refs::Braces,
    ),
    NOTES,
];

/// The text boxes each kind of step has, in order.
pub fn specs(kind: &str) -> &'static [Spec] {
    match kind {
        TOOL => &TOOL_BOXES,
        GENERATE => &GENERATE_BOXES,
        DECIDE => &DECIDE_BOXES,
        IF => &IF_BOXES,
        SWITCH => &SWITCH_BOXES,
        FOR_EACH => &FOR_EACH_BOXES,
        WHILE => &WHILE_BOXES,
        SET => &SET_BOXES,
        TRY => &TRY_BOXES,
        FLOW => &FLOW_BOXES,
        CODE => &CODE_BOXES,
        WAIT => &WAIT_BOXES,
        PARALLEL => &PARALLEL_BOXES,
        _ => &[],
    }
}

/// A kind of step as the Add step list shows it.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub kind: &'static str,
    pub label: &'static str,
    /// The heading it is listed under.
    pub group: &'static str,
    /// One line on what it is for.
    pub hint: &'static str,
}

const fn kind(
    kind: &'static str,
    label: &'static str,
    group: &'static str,
    hint: &'static str,
) -> Kind {
    Kind {
        kind,
        label,
        group,
        hint,
    }
}

/// "AI Agent" in the Add step list. It is not a kind of step of its own: it adds a tool step
/// that hands a task to an agent.
pub const AGENT: &str = "agent";

/// Whether a step of `kind` has more than one output: an If's Then and Else, a Switch's cases. Each
/// carries on in its own list, so nothing goes after the step itself, which would join them.
pub fn branches(kind: &str) -> bool {
    matches!(kind, IF | SWITCH)
}

const AFTER_BRANCH: &str =
    "Each output of an If or Switch carries on in its own list, so nothing goes after one.";

pub const COMMON: &str = "Common";
pub const MORE: &str = "More";

/// The kinds of step a person can add, in the order the list shows them: what most workflows are
/// made of first, then the rest.
pub const KINDS: [Kind; 16] = [
    kind(
        TOOL,
        "Tool",
        COMMON,
        "Run a command, read a file, fetch a web page",
    ),
    kind(
        GENERATE,
        "Basic LLM Chain",
        COMMON,
        "The model writes text from your instruction",
    ),
    kind(
        AGENT,
        "AI Agent",
        COMMON,
        "Hand a task to one of your agents, and use its answer",
    ),
    kind(
        IF,
        "If",
        COMMON,
        "Do one thing or another, depending on a result",
    ),
    kind(
        FOR_EACH,
        "Loop Over Items",
        COMMON,
        "The same steps for each file, line or name",
    ),
    kind(
        WAIT,
        "Wait",
        COMMON,
        "Wait a while, or stop until you say yes",
    ),
    kind(
        PARALLEL,
        "Parallel",
        COMMON,
        "Several lists of steps, side by side",
    ),
    kind(
        DECIDE,
        "Text Classifier",
        MORE,
        "The model picks one of the options you give it",
    ),
    kind(
        SWITCH,
        "Switch",
        MORE,
        "Different steps for different values",
    ),
    kind(
        WHILE,
        "Loop While",
        MORE,
        "Go round again while something is true",
    ),
    kind(
        TRY,
        "Retry On Fail",
        MORE,
        "Try again, then do something else if it still fails",
    ),
    kind(
        FLOW,
        "Execute Workflow",
        MORE,
        "Use a workflow you already made",
    ),
    kind(
        SET,
        "Edit Fields (Set)",
        MORE,
        "Work something out and keep it under a name",
    ),
    kind(CODE, "Code", MORE, "A few lines of code"),
    kind(
        crate::workflow::clock::DATE,
        "Get Date",
        MORE,
        "Today's date, weekday, day, month and year",
    ),
    kind(
        crate::workflow::clock::TIME,
        "Get Time",
        MORE,
        "The time now, in hours and minutes, with the time zone",
    ),
];

/// The kind of step an Add step list entry is.
pub fn kind_named(label: &str) -> Option<&'static str> {
    KINDS.iter().find(|k| k.label == label).map(|k| k.kind)
}

/// What a list of steps inside a step is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Then,
    Else,
    Case,
    Default,
    Body,
    /// What a `try` tries.
    Try,
    /// What a `try` does when that still fails.
    Catch,
    /// One branch of a `parallel` step; its name is the block's `when`.
    Branch,
}

/// A list of steps inside a step, and for a `switch` case the value it is for.
#[derive(Clone, PartialEq, Debug)]
pub struct Block {
    pub part: Part,
    pub when: TextEdit,
    pub steps: Vec<Node>,
}

impl Block {
    fn new(part: Part) -> Block {
        Block {
            part,
            when: TextEdit::new(""),
            steps: Vec::new(),
        }
    }
}

/// One step as it is edited.
#[derive(Clone, PartialEq, Debug)]
pub struct Node {
    pub kind: String,
    pub id: TextEdit,
    pub bind: TextEdit,
    /// For a tool step.
    pub tool: String,
    /// For a loop: carry on when a round fails.
    pub go_on: bool,
    /// For a switch: run every case that matches, not only the first.
    pub all: bool,
    /// For an AI step: the fields to answer with; none means plain text.
    pub reply: Vec<ReplyRow>,
    /// The fields the result of the step was found to have, whatever the kind of step.
    pub found: Vec<Field>,
    /// One per [`specs`] of the kind.
    pub fields: Vec<TextEdit>,
    pub blocks: Vec<Block>,
    /// For an `if` or a `while`: its condition said as "result, is, value". `None` when the
    /// condition is an expression that does not say that, and the `cond` box holds it.
    pub when: Option<Comparison>,
    /// For a tool step: what it is given, by the name of each argument.
    pub params: BTreeMap<String, Param>,
}

/// What an argument of a tool is, so what is typed in its box is saved as that.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ArgKind {
    #[default]
    Text,
    /// A whole number.
    Whole,
    Number,
    /// Yes or no.
    Flag,
    /// A list or an object, typed as JSON.
    Json,
}

/// One argument of a tool step, as it is edited.
#[derive(Clone, PartialEq, Debug)]
pub struct Param {
    pub edit: TextEdit,
    pub kind: ArgKind,
}

impl Param {
    /// The value the text says, or what is wrong with it. Nothing typed is no value. A number that
    /// holds a `{{reference}}` stays text, to be worked out when the step runs.
    fn value(&self, key: &str, at: &str) -> Result<Option<Value>, String> {
        let text = self.edit.text.as_str();
        if text.trim().is_empty() {
            return Ok(None);
        }
        let templated = text.contains("{{");
        let bad = |what: &str| format!("step {at}: {key} is {what}");
        Ok(Some(match self.kind {
            ArgKind::Text => Value::String(text.to_owned()),
            _ if templated => Value::String(text.to_owned()),
            ArgKind::Whole => Value::from(
                text.trim()
                    .parse::<i64>()
                    .map_err(|_| bad("a whole number"))?,
            ),
            ArgKind::Number => text
                .trim()
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .ok_or_else(|| bad("a number"))?,
            ArgKind::Flag => match text.trim() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err(bad("yes or no")),
            },
            ArgKind::Json => {
                serde_json::from_str(text).map_err(|e| bad(&format!("not JSON: {e}")))?
            }
        }))
    }

    fn of(value: &Value) -> Param {
        let (text, kind) = match value {
            Value::String(s) => (s.clone(), ArgKind::Text),
            Value::Bool(b) => (b.to_string(), ArgKind::Flag),
            Value::Number(n) if n.is_i64() || n.is_u64() => (n.to_string(), ArgKind::Whole),
            Value::Number(n) => (n.to_string(), ArgKind::Number),
            other => (
                serde_json::to_string_pretty(other).unwrap_or_default(),
                ArgKind::Json,
            ),
        };
        Param {
            edit: TextEdit::new(text),
            kind,
        }
    }
}

/// One field of the reply an AI step is asked for, as the editor holds it.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct ReplyRow {
    pub name: TextEdit,
    pub kind: FieldKind,
    /// A choice's options, written apart by commas.
    pub options: TextEdit,
    pub optional: bool,
}

impl ReplyRow {
    pub fn of(f: &Field) -> ReplyRow {
        ReplyRow {
            name: TextEdit::new(f.name.clone()),
            kind: f.kind,
            options: TextEdit::new(f.options.join(", ")),
            optional: f.optional,
        }
    }

    /// The field it is; options only for a choice.
    pub fn field(&self) -> Field {
        let options = if self.kind == FieldKind::Choice {
            self.options
                .text
                .split(',')
                .map(str::trim)
                .filter(|o| !o.is_empty())
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        Field {
            name: self.name.text.trim().to_owned(),
            kind: self.kind,
            options,
            optional: self.optional,
            ..Field::default()
        }
    }
}

/// One argument a tool takes, as a form shows it.
#[derive(Clone, PartialEq, Debug)]
pub struct ParamSpec {
    pub key: String,
    /// What the box is called: the argument's name in words.
    pub label: String,
    /// What it is for, from the tool's own description.
    pub about: String,
    /// The same, in full: shown under the box's name so what to type is plain.
    pub help: String,
    pub kind: ArgKind,
    pub required: bool,
    /// The values it may be, if the tool lists them.
    pub options: Vec<String>,
    /// Lines tall.
    pub lines: usize,
}

/// The arguments of a tool from its JSON schema, those it needs first. Names are made into words.
pub fn params_of(schema: &Value) -> Vec<ParamSpec> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut out: Vec<ParamSpec> = props
        .iter()
        .map(|(key, p)| {
            let kind = match p.get("type").and_then(Value::as_str) {
                Some("integer") => ArgKind::Whole,
                Some("number") => ArgKind::Number,
                Some("boolean") => ArgKind::Flag,
                Some("object" | "array") => ArgKind::Json,
                _ => ArgKind::Text,
            };
            let options: Vec<String> = p
                .get("enum")
                .and_then(Value::as_array)
                .map(|e| {
                    e.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let help = p
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let help = match help.char_indices().nth(240) {
                Some((i, _)) => format!("{}…", help[..i].trim_end()),
                None => help,
            };
            let about = p
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default();
            // A box shows it as its hint, on one line: the first sentence, cut short.
            let about = about.split_once(". ").map_or(about, |(first, _)| first);
            let about = match about.char_indices().nth(30) {
                Some((i, _)) => format!("{}…", about[..i].trim_end()),
                None => about.to_owned(),
            };
            let long = matches!(
                key.as_str(),
                "command" | "content" | "task" | "old_text" | "new_text" | "instruction"
            ) || kind == ArgKind::Json;
            // A schema may name a box in words of its own.
            let mut label = match p.get("title").and_then(Value::as_str) {
                Some(title) => title.to_owned(),
                None => key.replace(['_', '-'], " "),
            };
            if let Some(first) = label.get(..1) {
                label = format!("{}{}", first.to_uppercase(), &label[1..]);
            }
            ParamSpec {
                key: key.clone(),
                label,
                about,
                help,
                kind,
                required: required.contains(&key.as_str()),
                options: if kind == ArgKind::Text {
                    options
                } else {
                    Vec::new()
                },
                lines: if long { 3 } else { 1 },
            }
        })
        .collect();
    // What the tool needs comes first, in the order it names them.
    out.sort_by_key(|p| {
        required
            .iter()
            .position(|r| *r == p.key)
            .unwrap_or(usize::MAX)
    });
    out
}

/// A condition as "[result] [is / contains / …] [value]".
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Comparison {
    pub left: String,
    pub op: Op,
    pub right: TextEdit,
}

impl Comparison {
    /// The expression this says, once there is a result to look at.
    pub fn source(&self) -> Option<String> {
        cond::build(&self.left, self.op, &self.right.text)
    }
}

/// Where a list of steps is: through which step and which of its blocks, from the top. Empty is
/// the workflow's own steps.
pub type Place = Vec<(usize, usize)>;

/// A step: the list it is in, and where in it.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Loc {
    pub place: Place,
    pub index: usize,
}

fn lines_of(t: &TextEdit) -> Vec<String> {
    t.text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

fn opt(t: &TextEdit) -> Option<String> {
    (!t.text.trim().is_empty()).then(|| t.text.clone())
}

impl Node {
    /// A new, empty step of `kind`.
    pub fn new(kind: &str, id: String) -> Node {
        if kind == AGENT {
            return Node {
                tool: crate::tools::DELEGATE.to_owned(),
                ..Node::new(TOOL, id)
            };
        }
        // Get Date and Get Time are tool steps whose tool is the clock.
        if crate::workflow::clock::is(kind) {
            return Node {
                tool: kind.to_owned(),
                ..Node::new(TOOL, id)
            };
        }
        let blocks = match kind {
            IF => vec![Block::new(Part::Then), Block::new(Part::Else)],
            SWITCH => vec![Block::new(Part::Case), Block::new(Part::Default)],
            FOR_EACH | WHILE => vec![Block::new(Part::Body)],
            TRY => vec![Block::new(Part::Try), Block::new(Part::Catch)],
            PARALLEL => vec![Block::new(Part::Branch), Block::new(Part::Branch)],
            _ => Vec::new(),
        };
        Node {
            kind: kind.to_owned(),
            id: TextEdit::new(id),
            bind: TextEdit::new(""),
            tool: if kind == TOOL {
                STEP_TOOLS[0].to_owned()
            } else {
                String::new()
            },
            go_on: false,
            all: false,
            reply: Vec::new(),
            found: Vec::new(),
            fields: specs(kind).iter().map(|_| TextEdit::new("")).collect(),
            blocks,
            when: matches!(kind, IF | WHILE).then(Comparison::default),
            params: BTreeMap::new(),
        }
    }

    /// Whether it may ask for reply fields: an AI step, or Ask an agent.
    pub fn takes_reply(&self) -> bool {
        self.kind == GENERATE || (self.kind == TOOL && self.tool == crate::tools::DELEGATE)
    }

    /// What the step is called in the Add step list.
    pub fn label(&self) -> &'static str {
        let kind = if self.kind == TOOL && self.tool == crate::tools::DELEGATE {
            AGENT
        } else if self.kind == TOOL && crate::workflow::clock::is(&self.tool) {
            self.tool.as_str()
        } else {
            self.kind.as_str()
        };
        KINDS
            .iter()
            .find(|x| x.kind == kind)
            .map_or("Step", |x| x.label)
    }

    fn field_at(&self, key: &str) -> Option<&TextEdit> {
        let i = specs(&self.kind).iter().position(|s| s.key == key)?;
        self.fields.get(i)
    }

    fn set_field(&mut self, key: &str, text: impl Into<String>) {
        if let Some(i) = specs(&self.kind).iter().position(|s| s.key == key) {
            self.fields[i] = TextEdit::new(text);
        }
    }

    /// Takes a condition as it is saved: said in parts if it is one that can be, else as the
    /// expression it is.
    fn set_condition(&mut self, src: &str) {
        self.when = cond::parse(src).map(|(left, op, right)| Comparison {
            left,
            op,
            right: TextEdit::new(right),
        });
        if self.when.is_none() {
            self.set_field("cond", src);
        }
    }

    /// The condition as the expression it is, or what is typed in its box.
    pub fn condition_text(&self) -> String {
        self.condition().unwrap_or_default()
    }

    /// The condition of an `if` or `while`, whichever way it is written.
    fn condition(&self) -> Option<String> {
        match &self.when {
            Some(c) => c.source(),
            None => self.field_at("cond").and_then(opt),
        }
    }

    /// What a loop's body calls each item.
    pub fn item_name(&self) -> String {
        self.field_at("as")
            .map(|t| t.text.trim())
            .filter(|t| !t.is_empty())
            .unwrap_or("item")
            .to_owned()
    }

    pub fn from_step(s: &Step) -> Node {
        let mut n = Node::new(&s.kind, s.id.clone());
        n.bind = TextEdit::new(s.bind.clone().unwrap_or_default());
        n.found = s.found.clone();
        let text = |o: &Option<String>| o.clone().unwrap_or_default();
        match s.kind.as_str() {
            TOOL => {
                n.tool = s.tool.clone().unwrap_or_default();
                n.params = s
                    .args
                    .iter()
                    .flatten()
                    .map(|(k, v)| (k.clone(), Param::of(v)))
                    .collect();
                n.reply = s.reply.iter().map(ReplyRow::of).collect();
            }
            GENERATE => {
                n.set_field("instruction", text(&s.instruction));
                n.reply = s.reply.iter().map(ReplyRow::of).collect();
            }
            DECIDE => {
                n.set_field("question", text(&s.question));
                n.set_field("options", s.options.join("\n"));
                n.set_field("input", text(&s.input));
            }
            IF => {
                n.set_condition(&text(&s.cond));
                n.blocks[0].steps = s.then.iter().map(Node::from_step).collect();
                n.blocks[1].steps = s.otherwise.iter().map(Node::from_step).collect();
            }
            SWITCH => {
                n.all = s.all;
                n.set_field("on", text(&s.on));
                n.blocks = s
                    .cases
                    .iter()
                    .map(|c| Block {
                        part: Part::Case,
                        when: TextEdit::new(c.when.clone()),
                        steps: c.steps.iter().map(Node::from_step).collect(),
                    })
                    .collect();
                n.blocks.push(Block {
                    part: Part::Default,
                    when: TextEdit::new(""),
                    steps: s.default.iter().map(Node::from_step).collect(),
                });
            }
            FOR_EACH => {
                n.set_field("over", text(&s.over));
                n.set_field("as", text(&s.item));
                n.set_field("collect", text(&s.collect));
                n.go_on = s.on_error.as_deref() == Some(CONTINUE);
                n.blocks[0].steps = s.steps.iter().map(Node::from_step).collect();
            }
            WHILE => {
                n.set_condition(&text(&s.cond));
                n.set_field("max", s.max.map(|m| m.to_string()).unwrap_or_default());
                n.set_field("collect", text(&s.collect));
                n.blocks[0].steps = s.steps.iter().map(Node::from_step).collect();
            }
            TRY => {
                n.set_field(
                    "retries",
                    s.retries.map(|r| r.to_string()).unwrap_or_default(),
                );
                n.set_field(
                    "backoff_ms",
                    s.backoff_ms.map(|r| r.to_string()).unwrap_or_default(),
                );
                n.blocks[0].steps = s.steps.iter().map(Node::from_step).collect();
                n.blocks[1].steps = s.catch.iter().map(Node::from_step).collect();
            }
            CODE => n.set_field("script", text(&s.script)),
            PARALLEL => {
                n.go_on = s.on_error.as_deref() == Some(CONTINUE);
                n.blocks = s
                    .branches
                    .iter()
                    .map(|b| Block {
                        part: Part::Branch,
                        when: TextEdit::new(b.name.clone()),
                        steps: b.steps.iter().map(Node::from_step).collect(),
                    })
                    .collect();
            }
            WAIT => {
                n.set_field(
                    "seconds",
                    s.seconds.map(|n| n.to_string()).unwrap_or_default(),
                );
                n.set_field("approve", text(&s.approve));
            }
            FLOW => {
                n.set_field("workflow", text(&s.workflow));
                let given = s.inputs.clone().unwrap_or_default();
                n.set_field(
                    "inputs",
                    if given.is_empty() {
                        String::new()
                    } else {
                        serde_json::to_string_pretty(&given).unwrap_or_default()
                    },
                );
            }
            SET => {
                let lines: Vec<String> = s
                    .values
                    .iter()
                    .flatten()
                    .map(|(k, v)| format!("{k} = {v}"))
                    .collect();
                n.set_field("values", lines.join("\n"));
            }
            _ => {}
        }
        n.set_field("notes", text(&s.notes));
        if retried_alone(&s.kind) {
            n.set_field(
                "retries",
                s.retries.map(|r| r.to_string()).unwrap_or_default(),
            );
            n.set_field(
                "backoff_ms",
                s.backoff_ms.map(|r| r.to_string()).unwrap_or_default(),
            );
            n.go_on = s.on_error.as_deref() == Some(CONTINUE);
        }
        n
    }

    /// The step this is, with what is wrong with its text boxes added to `bad`.
    pub fn to_step(&self, at: &str, bad: &mut Vec<String>) -> Step {
        // How a problem names the step, so it can be shown on it.
        let here = format!("{at} ({:?})", self.id.text.trim());
        let get = |key: &str| self.field_at(key).and_then(opt);
        let steps = |b: &Block, bad: &mut Vec<String>, label: &str| {
            b.steps
                .iter()
                .enumerate()
                .map(|(i, n)| n.to_step(&format!("{label}.{}", i + 1), bad))
                .collect::<Vec<_>>()
        };
        let mut s = Step {
            id: self.id.text.trim().to_owned(),
            kind: self.kind.clone(),
            bind: opt(&self.bind).map(|b| b.trim().to_owned()),
            found: self.found.clone(),
            ..Step::default()
        };
        let whole = |key: &str, what: &str, bad: &mut Vec<String>| {
            let text = get(key)?;
            text.trim()
                .parse::<u32>()
                .map_err(|_| bad.push(format!("step {here}: {what} is a whole number")))
                .ok()
        };
        match self.kind.as_str() {
            TOOL => {
                s.tool = Some(self.tool.clone()).filter(|t| !t.is_empty());
                let mut args = serde_json::Map::new();
                for (key, param) in &self.params {
                    match param.value(key, &here) {
                        Ok(Some(v)) => {
                            args.insert(key.clone(), v);
                        }
                        Ok(None) => {}
                        Err(why) => bad.push(why),
                    }
                }
                s.args = Some(args).filter(|a| !a.is_empty());
                if self.takes_reply() {
                    s.reply = self.reply.iter().map(ReplyRow::field).collect();
                }
            }
            GENERATE => {
                s.instruction = get("instruction");
                s.reply = self.reply.iter().map(ReplyRow::field).collect();
            }
            DECIDE => {
                s.question = get("question");
                s.options = self.field_at("options").map(lines_of).unwrap_or_default();
                s.input = get("input");
            }
            IF => {
                s.cond = self.condition();
                s.then = steps(&self.blocks[0], bad, at);
                s.otherwise = steps(&self.blocks[1], bad, at);
            }
            SWITCH => {
                s.on = get("on");
                s.all = self.all;
                for b in &self.blocks {
                    if b.part == Part::Default {
                        s.default = steps(b, bad, at);
                    } else {
                        s.cases.push(Case {
                            when: b.when.text.clone(),
                            steps: steps(b, bad, at),
                        });
                    }
                }
            }
            FOR_EACH => {
                s.over = get("over");
                s.item = get("as").map(|a| a.trim().to_owned());
                s.collect = get("collect");
                s.on_error = self.go_on.then(|| CONTINUE.to_owned());
                s.steps = steps(&self.blocks[0], bad, at);
            }
            WHILE => {
                s.cond = self.condition();
                s.collect = get("collect");
                if let Some(m) = get("max") {
                    match m.trim().parse::<u32>() {
                        Ok(n) => s.max = Some(n),
                        Err(_) => {
                            bad.push(format!("step {here}: the most rounds is a whole number"))
                        }
                    }
                }
                s.steps = steps(&self.blocks[0], bad, at);
            }
            TRY => {
                s.retries = whole("retries", "how many times to try again", bad);
                s.backoff_ms = whole("backoff_ms", "the wait between tries", bad);
                s.steps = steps(&self.blocks[0], bad, at);
                s.catch = steps(&self.blocks[1], bad, at);
            }
            CODE => s.script = get("script"),
            PARALLEL => {
                s.on_error = self.go_on.then(|| CONTINUE.to_owned());
                for b in &self.blocks {
                    s.branches.push(Branch {
                        // Pasted in, or kept from before spaces were typed as underscores.
                        name: b.when.text.trim().replace(' ', "_"),
                        steps: steps(b, bad, at),
                    });
                }
            }
            WAIT => {
                s.approve = get("approve");
                if let Some(n) = get("seconds") {
                    match n.trim().parse::<u32>() {
                        Ok(n) => s.seconds = Some(n),
                        Err(_) => bad.push(format!("step {here}: the seconds are a whole number")),
                    }
                }
            }
            FLOW => {
                s.workflow = get("workflow").map(|w| w.trim().to_owned());
                if let Some(text) = get("inputs") {
                    match serde_json::from_str::<Value>(&text) {
                        Ok(Value::Object(m)) => s.inputs = Some(m).filter(|m| !m.is_empty()),
                        Ok(_) => bad.push(format!("step {here}: what to give is a JSON object, like {{\"folder\": \"notes\"}}")),
                        Err(e) => bad.push(format!("step {here}: what to give is not JSON: {e}")),
                    }
                }
            }
            SET => {
                let mut values = BTreeMap::new();
                for line in self.field_at("values").map(lines_of).unwrap_or_default() {
                    match line.split_once('=') {
                        Some((name, src)) => {
                            values.insert(name.trim().to_owned(), src.trim().to_owned());
                        }
                        None => bad.push(format!(
                            "step {here}: write each value as name = expression, not {line:?}"
                        )),
                    }
                }
                s.values = Some(values).filter(|v| !v.is_empty());
            }
            _ => {}
        }
        s.notes = get("notes");
        if retried_alone(&self.kind) {
            s.retries = whole("retries", "how many times to try again", bad);
            s.backoff_ms = whole("backoff_ms", "the wait between tries", bad);
            s.on_error = self.go_on.then(|| CONTINUE.to_owned());
        }
        s
    }
}

/// One of a workflow's inputs as it is edited.
#[derive(Clone, PartialEq, Debug)]
pub struct InputRow {
    pub name: TextEdit,
    /// `string`, `number` or `boolean`.
    pub kind: &'static str,
    pub description: TextEdit,
    pub default: TextEdit,
}

/// Leaves `node` holding only the way down to the step at `index` of the list `place` names, and
/// that step last in its list. Of a `parallel` step only the branch on the way runs; the other
/// blocks of an `if`, `switch` or `try` stay, since only one of them runs anyway, and emptied they
/// would not be a workflow that can run.
fn cut_after(node: &mut Node, place: &[(usize, usize)], index: usize) {
    let Some(&(_, mut block)) = place.first() else {
        return;
    };
    if node.kind == PARALLEL && block < node.blocks.len() {
        let kept = node.blocks.swap_remove(block);
        node.blocks = vec![kept];
        block = 0;
    }
    let Some(list) = node.blocks.get_mut(block).map(|b| &mut b.steps) else {
        return;
    };
    let before = list.len();
    match place.get(1) {
        Some(&(next, _)) => {
            list.truncate(next + 1);
            if let Some(inner) = list.get_mut(next) {
                cut_after(inner, &place[1..], index);
            }
        }
        None => list.truncate(index + 1),
    }
    // What a loop collects may be made by a step cut away: then it gives what its last step gave.
    if list.len() < before {
        node.set_field("collect", "");
    }
}

/// What a new workflow is called until it is renamed: "My workflow", then "My workflow 2", "My
/// workflow 3" and so on, the first that is not already a name (capitals aside).
pub fn new_workflow_name<'a>(taken: impl IntoIterator<Item = &'a str>) -> String {
    free_name("My workflow", taken)
}

/// `base`, or `base 2`, `base 3` and so on: the first that is not in `taken` (capitals aside).
pub fn free_name<'a>(base: &str, taken: impl IntoIterator<Item = &'a str>) -> String {
    let taken: Vec<String> = taken.into_iter().map(|n| n.trim().to_lowercase()).collect();
    let free = |name: &str| !taken.contains(&name.to_lowercase());
    if free(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base} {n}"))
        .find(|name| free(name))
        .unwrap_or_else(|| base.to_owned())
}

pub const INPUT_KINDS: [&str; 3] = ["string", "number", "boolean"];

/// What a box of the editor is, for finding it again when it is typed in.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Target {
    Name,
    Goal,
    Success,
    InputName(usize),
    InputDescription(usize),
    InputDefault(usize),
    Id(Loc),
    Bind(Loc),
    Field(Loc, usize),
    /// The value a `switch` case is for: its block.
    When(Loc, usize),
    /// What an `if` or `while` compares against.
    Right(Loc),
    /// An argument of a tool step: its name, and what it is, which it is made as when first typed in.
    Param(Loc, String, ArgKind),
    /// The name of a field of an AI step's reply.
    Reply(Loc, usize),
    /// The options of a choice field of an AI step's reply.
    ReplyOptions(Loc, usize),
    /// A script workflow's code.
    Script,
}

/// Which pop-up list of the editor is open; one at a time.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Menu {
    /// Which of its agents a run or test from the editor uses.
    Runner,
    /// A message trigger's channel, agent, senders and what it hears.
    TriggerChannel,
    TriggerAgent,
    TriggerFrom,
    TriggerHeard,
    InputKind(usize),
    /// The type of a field of an AI step's reply.
    ReplyKind(Loc, usize),
    /// Add a step at the end of this list.
    Add(Place),
    /// Add a step at this position in this list.
    AddAt(Place, usize),
    /// The Add step button in the graph's header, which adds after the selected step.
    AddStep,
    /// What an `if` or `while` looks at.
    Left(Loc),
    /// The choices of one argument of a tool step.
    Param(Loc, String),
    /// The workflow a `flow` step runs.
    Flow(Loc),
    /// How it compares.
    Compare(Loc),
}

/// A workflow being made or changed.
#[derive(Debug)]
pub struct Editor {
    /// The workflow being changed; `None` for a new one.
    pub workflow: Option<String>,
    /// The agents that may run it: what its agent picker shows. For a saved workflow they are the
    /// agents that list it (`Agent::workflows`), and picking one changes that list at once; a new
    /// one keeps them here until it is first kept.
    pub agents: Vec<String>,
    /// Which of `agents` a run or test from the editor uses; empty while there is none.
    pub runner: String,
    pub name: TextEdit,
    pub goal: TextEdit,
    pub success: TextEdit,
    pub inputs: Vec<InputRow>,
    pub steps: Vec<Node>,
    /// A script workflow's code; `None` for a workflow of steps.
    pub script: Option<TextEdit>,
    /// What the checker found in the code as of the last check: problems to mark, and the names
    /// it binds, to finish.
    pub script_report: super::script_check::Report,
    /// The tools the script may call, taken when it was opened or last checked.
    pub script_tools: Vec<super::script_check::ToolInfo>,
    pub trigger: TriggerEdit,
    /// The live copy, kept so saving a draft does not lose it.
    published: Option<Published>,
    /// What is wrong, as of the last check.
    pub problems: Vec<String>,
    /// The steps as they were before each change to their structure, newest last, with what the
    /// change was. Typing in a box is not one: it has the box's own undo.
    undo: Vec<(String, Vec<Node>)>,
    redo: Vec<(String, Vec<Node>)>,
}

/// What starts the workflow, as typed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TriggerKind {
    Manual,
    Schedule,
    Message,
    /// One a newer Oido wrote: kept as it is, not changed here.
    Newer,
}

/// What starts the workflow, as typed: manual, a schedule, or a message, with a value for each
/// input.
#[derive(Debug)]
pub struct TriggerEdit {
    pub kind: TriggerKind,
    pub timing: TimingForm,
    /// A value per input, by the input's name; an input with no box typed in gets its default.
    pub inputs: BTreeMap<String, TextEdit>,
    /// A message trigger's settings but `chats`, `when` and `inputs`, which are typed below.
    pub message: MessageTrigger,
    /// Chat ids or titles, one per line.
    pub chats: TextEdit,
    pub when: TextEdit,
    /// A newer Oido's trigger, kept to be saved back as it was.
    newer: Option<Value>,
}

impl TriggerEdit {
    pub fn manual() -> TriggerEdit {
        TriggerEdit {
            kind: TriggerKind::Manual,
            timing: TimingForm::new(),
            inputs: BTreeMap::new(),
            message: MessageTrigger {
                channel: MESSAGE_CHANNELS[0].to_owned(),
                reply: true,
                ..MessageTrigger::default()
            },
            chats: TextEdit::new(""),
            when: TextEdit::new(""),
            newer: None,
        }
    }

    pub fn of(t: &Trigger) -> TriggerEdit {
        let boxes = |inputs: &Map<String, Value>| {
            inputs
                .iter()
                .map(|(name, v)| (name.clone(), TextEdit::new(super::template::as_text(v))))
                .collect()
        };
        match t {
            Trigger::Manual => TriggerEdit::manual(),
            Trigger::Schedule { timing, inputs } => TriggerEdit {
                kind: TriggerKind::Schedule,
                timing: TimingForm::of(timing, &chrono::Local),
                inputs: boxes(inputs),
                ..TriggerEdit::manual()
            },
            Trigger::Message(m) => TriggerEdit {
                kind: TriggerKind::Message,
                inputs: boxes(&m.inputs),
                chats: TextEdit::new(m.chats.join("\n")),
                when: TextEdit::new(m.when.clone()),
                message: MessageTrigger {
                    chats: Vec::new(),
                    when: String::new(),
                    inputs: Map::new(),
                    ..m.clone()
                },
                ..TriggerEdit::manual()
            },
            Trigger::Newer(v) => TriggerEdit {
                kind: TriggerKind::Newer,
                newer: Some(v.clone()),
                ..TriggerEdit::manual()
            },
        }
    }

    /// Switches what starts it. A new "every" schedule starts counting now, so reading it again
    /// gives the same timing. A newer Oido's trigger, once left, is gone.
    pub fn set_kind(&mut self, kind: TriggerKind, now: i64) {
        self.kind = kind;
        if kind == TriggerKind::Schedule && self.timing.every_start.is_none() {
            self.timing.every_start = Some(now);
        }
    }

    /// The trigger as typed. What is wrong with it goes in `bad`.
    fn read(&self, inputs: &BTreeMap<String, Input>, bad: &mut Vec<String>) -> Trigger {
        let given = || {
            inputs
                .keys()
                .filter_map(|name| {
                    let text = self.inputs.get(name)?.text.trim().to_owned();
                    (!text.is_empty()).then(|| (name.clone(), Value::String(text)))
                })
                .collect()
        };
        match self.kind {
            TriggerKind::Manual => Trigger::Manual,
            TriggerKind::Newer => self.newer.clone().map_or(Trigger::Manual, Trigger::Newer),
            TriggerKind::Message => Trigger::Message(MessageTrigger {
                chats: lines_of(&self.chats),
                when: self.when.text.trim().to_owned(),
                inputs: given(),
                ..self.message.clone()
            }),
            TriggerKind::Schedule => match self.timing.read(crate::app::now(), &chrono::Local) {
                Ok(timing) => Trigger::Schedule {
                    timing,
                    inputs: given(),
                },
                Err(why) => {
                    bad.push(format!("trigger: {why}"));
                    Trigger::Manual
                }
            },
        }
    }
}

/// How many changes can be taken back.
const HISTORY: usize = 200;

impl Editor {
    /// A new workflow with the name it starts with: [`new_workflow_name`] among the names taken.
    pub fn blank_named<'a>(taken: impl IntoIterator<Item = &'a str>) -> Editor {
        let mut ed = Editor::blank();
        ed.name = TextEdit::new(new_workflow_name(taken));
        ed
    }

    pub fn blank() -> Editor {
        Editor {
            workflow: None,
            agents: Vec::new(),
            runner: String::new(),
            name: TextEdit::new(""),
            goal: TextEdit::new(""),
            success: TextEdit::new(""),
            inputs: Vec::new(),
            steps: Vec::new(),
            script: None,
            script_report: Default::default(),
            script_tools: Vec::new(),
            trigger: TriggerEdit::manual(),
            published: None,
            problems: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn from_saved(w: &Saved) -> Editor {
        let d = &w.definition;
        Editor {
            workflow: Some(w.id.clone()),
            agents: Vec::new(),
            runner: String::new(),
            name: TextEdit::new(w.name.clone()),
            goal: TextEdit::new(w.goal.clone()),
            success: TextEdit::new(d.success.clone()),
            inputs: d
                .inputs
                .iter()
                .map(|(name, i)| InputRow {
                    name: TextEdit::new(name.clone()),
                    kind: INPUT_KINDS
                        .into_iter()
                        .find(|k| *k == i.kind)
                        .unwrap_or("string"),
                    description: TextEdit::new(i.description.clone()),
                    default: TextEdit::new(
                        i.default
                            .as_ref()
                            .map(super::template::as_text)
                            .unwrap_or_default(),
                    ),
                })
                .collect(),
            steps: d.steps.iter().map(Node::from_step).collect(),
            script: d.is_script().then(|| TextEdit::new(d.script.clone())),
            script_report: Default::default(),
            script_tools: Vec::new(),
            trigger: TriggerEdit::of(&d.trigger),
            published: w.published.clone(),
            problems: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    /// The definition the boxes say, and every problem with it: what could not be read, then what
    /// [`validate`] finds.
    pub fn definition(&self) -> Result<Definition, Vec<String>> {
        self.build(&self.steps)
    }

    /// The workflow as it stands, finished or not, to keep as a draft: what is typed that cannot
    /// be read is left out, and what is wrong with it is not reported here.
    pub fn draft(&self, id: &str, created_at: i64) -> Saved {
        let (definition, _) = self.build_lenient(&self.steps);
        Saved {
            id: id.to_owned(),
            name: match self.name.text.trim() {
                "" => "Untitled workflow".to_owned(),
                name => name.to_owned(),
            },
            goal: self.goal.text.trim().to_owned(),
            definition,
            created_at,
            published: self.published.clone(),
        }
    }

    /// The step whose results are the ones this step starts from: the one before it in its list,
    /// or if it is the first, the one before the step it is in, and so on outwards.
    pub fn step_before(&self, at: &Loc) -> Option<Loc> {
        if at.index > 0 {
            return Some(Loc {
                place: at.place.clone(),
                index: at.index - 1,
            });
        }
        let (&(holder, _), outer) = at.place.split_last()?;
        self.step_before(&Loc {
            place: outer.to_vec(),
            index: holder,
        })
    }

    /// The workflow as far as the step at `at`, for running that far: the steps after it, and
    /// inside a step that holds it, the steps after it and the other lists, are left out, so a
    /// step still to be finished somewhere else cannot stop it. Only what is kept is checked.
    pub fn definition_through(&self, at: &Loc) -> Result<Definition, Vec<String>> {
        let top = at.place.first().map_or(at.index, |(step, _)| *step);
        let mut steps: Vec<Node> = self.steps.iter().take(top + 1).cloned().collect();
        if let Some(node) = steps.get_mut(top) {
            cut_after(node, &at.place, at.index);
        }
        self.build(&steps)
    }

    fn build(&self, nodes: &[Node]) -> Result<Definition, Vec<String>> {
        match self.build_lenient(nodes) {
            (def, bad) if bad.is_empty() => Ok(def),
            (_, bad) => Err(bad),
        }
    }

    /// The workflow and everything wrong with it, together.
    fn build_lenient(&self, nodes: &[Node]) -> (Definition, Vec<String>) {
        let mut bad = Vec::new();
        let mut inputs = BTreeMap::new();
        for row in &self.inputs {
            let name = row.name.text.trim().to_owned();
            let default = match (opt(&row.default), row.kind) {
                (None, _) => None,
                (Some(t), "number") => match t.trim().parse::<f64>() {
                    Ok(n) if n.fract() == 0.0 && n.abs() < 1e15 => Some(Value::from(n as i64)),
                    Ok(n) => serde_json::Number::from_f64(n).map(Value::Number),
                    Err(_) => {
                        bad.push(format!("input {name:?}: the default is not a number"));
                        None
                    }
                },
                (Some(t), "boolean") => match t.trim().to_lowercase().as_str() {
                    "true" | "yes" => Some(Value::Bool(true)),
                    "false" | "no" => Some(Value::Bool(false)),
                    _ => {
                        bad.push(format!("input {name:?}: the default is true or false"));
                        None
                    }
                },
                (Some(t), _) => Some(Value::String(t)),
            };
            if inputs
                .insert(
                    name.clone(),
                    Input {
                        kind: row.kind.to_owned(),
                        description: row.description.text.trim().to_owned(),
                        default,
                    },
                )
                .is_some()
            {
                bad.push(format!("input {name:?} is there twice"));
            }
        }
        let trigger = self.trigger.read(&inputs, &mut bad);
        let steps = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| n.to_step(&(i + 1).to_string(), &mut bad))
            .collect();
        let script = self
            .script
            .as_ref()
            .map(|code| code.text.clone())
            .unwrap_or_default();
        let blank_script = self.script.is_some() && script.trim().is_empty();
        let def = Definition {
            script,
            inputs,
            steps,
            success: self.success.text.trim().to_owned(),
            trigger,
        };
        if blank_script {
            bad.push("The script is empty.".to_owned());
        } else if let Err(more) = validate(&def) {
            bad.extend(more);
        }
        (def, bad)
    }

    /// Whether there is nothing in it yet to keep: no step, or a script with no code.
    pub fn is_empty(&self) -> bool {
        match &self.script {
            Some(code) => code.text.trim().is_empty(),
            None => self.steps.is_empty(),
        }
    }

    /// The live copy changed (published or taken down) while the editor was open.
    pub fn set_published(&mut self, published: Option<Published>) {
        self.published = published;
    }

    /// Looks again at what is typed and keeps what is wrong with it.
    pub fn check(&mut self) {
        self.problems = self.definition().err().unwrap_or_default();
        if let Some(why) = self.basics() {
            self.problems.insert(0, why);
        }
    }

    /// What is missing before anything else: a name.
    fn basics(&self) -> Option<String> {
        self.name
            .text
            .trim()
            .is_empty()
            .then(|| "The workflow needs a name.".to_owned())
    }

    /// The workflow, if it is good to save. `created_at` is for a new one.
    pub fn saved(&self, id: &str, created_at: i64) -> Result<Saved, Vec<String>> {
        let definition = self.definition()?;
        if let Some(why) = self.basics() {
            return Err(vec![why]);
        }
        Ok(Saved {
            id: id.to_owned(),
            name: self.name.text.trim().to_owned(),
            goal: self.goal.text.trim().to_owned(),
            definition,
            created_at,
            published: self.published.clone(),
        })
    }

    // ---- changing the tree

    pub fn block_mut(&mut self, place: &Place) -> Option<&mut Vec<Node>> {
        let mut list = &mut self.steps;
        for &(step, block) in place {
            list = &mut list.get_mut(step)?.blocks.get_mut(block)?.steps;
        }
        Some(list)
    }

    pub fn node_mut(&mut self, at: &Loc) -> Option<&mut Node> {
        self.block_mut(&at.place)?.get_mut(at.index)
    }

    /// An id no step has.
    fn fresh_id(&self) -> String {
        let mut used = Vec::new();
        collect_ids(&self.steps, &mut used);
        (1..)
            .map(|n| format!("step-{n}"))
            .find(|id| !used.contains(id))
            .unwrap_or_default()
    }

    /// Remembers the steps as they are, before a change called `what`.
    fn record(&mut self, what: &str) {
        self.undo.push((what.to_owned(), self.steps.clone()));
        if self.undo.len() > HISTORY {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// What undo would take back, if anything.
    pub fn undoes(&self) -> Option<&str> {
        self.undo.last().map(|(what, _)| what.as_str())
    }

    /// What redo would do again, if anything.
    pub fn redoes(&self) -> Option<&str> {
        self.redo.last().map(|(what, _)| what.as_str())
    }

    /// Takes back the last change to the steps. Gives what it was.
    pub fn undo(&mut self) -> Option<String> {
        let (what, steps) = self.undo.pop()?;
        self.redo
            .push((what.clone(), std::mem::replace(&mut self.steps, steps)));
        Some(what)
    }

    /// Does again what undo took back. Gives what it was.
    pub fn redo(&mut self) -> Option<String> {
        let (what, steps) = self.redo.pop()?;
        self.undo
            .push((what.clone(), std::mem::replace(&mut self.steps, steps)));
        Some(what)
    }

    /// Adds a step of `kind` at the end of the list at `place`.
    pub fn add(&mut self, place: &Place, kind: &str) {
        self.add_at(place, usize::MAX, kind);
    }

    /// Adds a step of `kind` to the list at `place`, at `index` (the end if that is past it). Gives
    /// where it went.
    pub fn add_at(&mut self, place: &Place, index: usize, kind: &str) -> Option<Loc> {
        let len = self.block_mut(place)?.len();
        let index = index.min(len);
        if index == len && self.ends_in_branch(place) {
            return None;
        }
        let node = Node::new(kind, self.fresh_id());
        self.record("Add step");
        self.block_mut(place)?.insert(index, node);
        self.name_required_results();
        Some(Loc {
            place: place.clone(),
            index,
        })
    }

    /// Gives the result of every step that must keep one (an answer, a flow's output, values) a
    /// name where it has none, so nothing has to be filled in just to let the workflow run.
    pub fn name_required_results(&mut self) {
        fn walk(list: &mut [Node], taken: &mut Vec<String>) {
            for n in list {
                if matches!(n.kind.as_str(), DECIDE | FLOW | SET) && n.bind.text.trim().is_empty() {
                    let name = fresh_name(n, taken);
                    taken.push(name.clone());
                    n.bind = TextEdit::new(name);
                }
                for block in &mut n.blocks {
                    walk(&mut block.steps, taken);
                }
            }
        }
        let mut taken = Vec::new();
        collect_binds(&self.steps, &mut taken);
        walk(&mut self.steps, &mut taken);
    }

    pub fn remove(&mut self, at: &Loc) {
        let there = self
            .block_mut(&at.place)
            .is_some_and(|list| at.index < list.len());
        if there {
            self.record("Delete step");
            if let Some(list) = self.block_mut(&at.place) {
                list.remove(at.index);
            }
        }
    }

    /// Moves a step up (`-1`) or down (`1`) among its list.
    pub fn shift(&mut self, at: &Loc, by: isize) {
        let Some(list) = self.block_mut(&at.place) else {
            return;
        };
        let to = at.index.checked_add_signed(by);
        if let Some(to) = to.filter(|t| *t < list.len() && at.index < list.len()) {
            self.record("Move step");
            if let Some(list) = self.block_mut(&at.place) {
                list.swap(at.index, to);
            }
        }
    }

    /// Whether `to` is a list inside the step at `from`, or the step's own: where it cannot go.
    fn within(from: &Loc, to: &Place) -> bool {
        let depth = from.place.len();
        to.len() > depth && to[..depth] == from.place[..] && to[depth].0 == from.index
    }

    /// Moves the step at `from` to the position `to` (a list and an index in it, counted as the
    /// lists are now). Gives where the step ends up. It cannot go inside itself, and a move that
    /// changes nothing is not recorded.
    pub fn move_to(&mut self, from: &Loc, to: &Loc) -> Result<Loc, &'static str> {
        if self.node_mut(from).is_none() {
            return Err("There is no such step.");
        }
        if Self::within(from, &to.place) {
            return Err("A step cannot go inside itself.");
        }
        let len = self
            .block_mut(&to.place)
            .map(|l| l.len())
            .ok_or("There is nowhere to put it.")?;
        if to.index > len {
            return Err("There is nowhere to put it.");
        }
        if to.place == from.place && (to.index == from.index || to.index == from.index + 1) {
            return Ok(from.clone());
        }
        if to.index == len && self.ends_in_branch(&to.place) {
            return Err(AFTER_BRANCH);
        }
        self.record("Move step");
        let node = self
            .block_mut(&from.place)
            .map(|l| l.remove(from.index))
            .ok_or("There is no such step.")?;
        // Taking it out moved what came after it up by one, in its own list and in the path to
        // the new place if that goes through one of them.
        let mut place = to.place.clone();
        let mut index = to.index;
        let depth = from.place.len();
        if place == from.place && index > from.index {
            index -= 1;
        } else if place.len() > depth
            && place[..depth] == from.place[..]
            && place[depth].0 > from.index
        {
            place[depth].0 -= 1;
        }
        let list = self
            .block_mut(&place)
            .ok_or("There is nowhere to put it.")?;
        list.insert(index.min(list.len()), node);
        Ok(Loc { place, index })
    }

    /// Puts a copy of the step at `from` at the position `to`, with ids of its own and its results
    /// kept under new names so none is taken twice. Gives where the copy is.
    pub fn duplicate(&mut self, from: &Loc, to: &Loc) -> Result<Loc, &'static str> {
        let mut copy = self.node_mut(from).ok_or("There is no such step.")?.clone();
        let len = self
            .block_mut(&to.place)
            .map(|l| l.len())
            .ok_or("There is nowhere to put it.")?;
        if to.index >= len && self.ends_in_branch(&to.place) {
            return Err(AFTER_BRANCH);
        }
        let mut ids = Vec::new();
        collect_ids(&self.steps, &mut ids);
        let mut binds = Vec::new();
        collect_binds(&self.steps, &mut binds);
        renew(&mut copy, &mut ids, &mut binds);
        self.record("Duplicate step");
        let index = to.index.min(len);
        self.block_mut(&to.place)
            .ok_or("There is nowhere to put it.")?
            .insert(index, copy);
        Ok(Loc {
            place: to.place.clone(),
            index,
        })
    }

    /// Adds a case before the default of the `switch` at `at`.
    pub fn add_case(&mut self, at: &Loc) {
        if self.node_mut(at).is_some_and(|n| n.kind == SWITCH) {
            self.record("Add case");
            if let Some(n) = self.node_mut(at) {
                let at = n.blocks.len().saturating_sub(1);
                n.blocks.insert(at, Block::new(Part::Case));
            }
        }
    }

    /// Adds a branch at the end of the `parallel` step at `at`.
    pub fn add_branch(&mut self, at: &Loc) {
        if self.node_mut(at).is_some_and(|n| n.kind == PARALLEL) {
            self.record("Add branch");
            if let Some(n) = self.node_mut(at) {
                n.blocks.push(Block::new(Part::Branch));
            }
        }
    }

    pub fn remove_branch(&mut self, at: &Loc, block: usize) {
        let there = self.node_mut(at).is_some_and(|n| {
            n.kind == PARALLEL && n.blocks.get(block).is_some_and(|b| b.part == Part::Branch)
        });
        if there {
            self.record("Delete branch");
            if let Some(n) = self.node_mut(at) {
                n.blocks.remove(block);
            }
        }
    }

    pub fn remove_case(&mut self, at: &Loc, block: usize) {
        let there = self.node_mut(at).is_some_and(|n| {
            n.kind == SWITCH && n.blocks.get(block).is_some_and(|b| b.part == Part::Case)
        });
        if there {
            self.record("Delete case");
            if let Some(n) = self.node_mut(at) {
                n.blocks.remove(block);
            }
        }
    }

    /// The text box a [`Target`] names.
    pub fn text_mut(&mut self, which: &Target) -> Option<&mut TextEdit> {
        match which {
            Target::Name => Some(&mut self.name),
            Target::Script => self.script.as_mut(),
            Target::Goal => Some(&mut self.goal),
            Target::Success => Some(&mut self.success),
            Target::InputName(i) => self.inputs.get_mut(*i).map(|r| &mut r.name),
            Target::InputDescription(i) => self.inputs.get_mut(*i).map(|r| &mut r.description),
            Target::InputDefault(i) => self.inputs.get_mut(*i).map(|r| &mut r.default),
            Target::Id(at) => self.node_mut(at).map(|n| &mut n.id),
            Target::Bind(at) => self.node_mut(at).map(|n| &mut n.bind),
            Target::Field(at, i) => self.node_mut(at).and_then(|n| n.fields.get_mut(*i)),
            Target::Param(at, key, kind) => self.node_mut(at).map(|n| {
                &mut n
                    .params
                    .entry(key.clone())
                    .or_insert_with(|| Param {
                        edit: TextEdit::new(""),
                        kind: *kind,
                    })
                    .edit
            }),
            Target::Reply(at, i) => self
                .node_mut(at)
                .and_then(|n| n.reply.get_mut(*i))
                .map(|r| &mut r.name),
            Target::ReplyOptions(at, i) => self
                .node_mut(at)
                .and_then(|n| n.reply.get_mut(*i))
                .map(|r| &mut r.options),
            Target::Right(at) => self
                .node_mut(at)
                .and_then(|n| n.when.as_mut())
                .map(|c| &mut c.right),
            Target::When(at, b) => self
                .node_mut(at)
                .and_then(|n| n.blocks.get_mut(*b))
                .map(|b| &mut b.when),
        }
    }

    /// What a box at `at` can reach, in order: the inputs, the steps before it (those of the lists
    /// it is in too), and inside a loop its item and `index`. A `while` condition also sees what
    /// its body makes.
    fn scope(&self, at: &Loc, key: Option<&str>) -> Vec<Seen> {
        let mut seen: Vec<Seen> = self
            .inputs
            .iter()
            .map(|r| r.name.text.trim())
            .filter(|n| !n.is_empty())
            .map(|n| Seen::Input(n.to_owned()))
            .collect();
        let before = |place: &Place, n: usize, seen: &mut Vec<Seen>| {
            seen.extend((0..n).map(|index| {
                Seen::Step(Loc {
                    place: place.clone(),
                    index,
                })
            }));
        };
        let mut list = &self.steps;
        let mut place = Place::new();
        for &(step, block) in &at.place {
            let Some(node) = list.get(step) else {
                return seen;
            };
            before(&place, step, &mut seen);
            match node.kind.as_str() {
                FOR_EACH => {
                    seen.push(Seen::Item(node.item_name()));
                    seen.push(Seen::Index);
                }
                WHILE => seen.push(Seen::Index),
                TRY if block == 1 => seen.push(Seen::Error),
                _ => {}
            }
            let Some(b) = node.blocks.get(block) else {
                return seen;
            };
            list = &b.steps;
            place.push((step, block));
        }
        before(&place, at.index.min(list.len()), &mut seen);
        // A loop's own box that reads what a round made sees the round: its body's results too.
        let in_round = |node: &Node| match (node.kind.as_str(), key) {
            (WHILE, Some("cond" | "collect")) => Some(false),
            (FOR_EACH, Some("collect")) => Some(true),
            _ => None,
        };
        if let Some(node) = list.get(at.index)
            && let Some(with_item) = in_round(node)
        {
            if with_item {
                seen.push(Seen::Item(node.item_name()));
            }
            seen.push(Seen::Index);
            let mut inner = place.clone();
            inner.push((at.index, 0));
            if key == Some("collect") {
                // What the lists inside the body bound too, empty where the list did not run.
                fn nested(place: &Place, list: &[Node], seen: &mut Vec<Seen>) {
                    for (index, n) in list.iter().enumerate() {
                        seen.push(Seen::Step(Loc {
                            place: place.clone(),
                            index,
                        }));
                        if n.kind != PARALLEL {
                            for (b, block) in n.blocks.iter().enumerate() {
                                let mut inside = place.clone();
                                inside.push((index, b));
                                nested(&inside, &block.steps, seen);
                            }
                        }
                    }
                }
                nested(&inner, &node.blocks[0].steps, &mut seen);
            } else {
                before(&inner, node.blocks[0].steps.len(), &mut seen);
            }
        }
        seen
    }

    /// The steps of the list at `place`.
    pub fn list(&self, place: &Place) -> Option<&[Node]> {
        let mut list = &self.steps;
        for &(step, block) in place {
            list = &list.get(step)?.blocks.get(block)?.steps;
        }
        Some(list)
    }

    /// Whether the list at `place` ends in an If or Switch. Nothing is added after one; a workflow
    /// that has steps there already keeps them.
    pub fn ends_in_branch(&self, place: &Place) -> bool {
        self.list(place)
            .and_then(|l| l.last())
            .is_some_and(|n| branches(&n.kind))
    }

    pub fn node(&self, at: &Loc) -> Option<&Node> {
        let mut list = &self.steps;
        for &(step, block) in &at.place {
            list = &list.get(step)?.blocks.get(block)?.steps;
        }
        list.get(at.index)
    }

    /// How many steps there are, counting those inside other steps.
    pub fn step_count(&self) -> usize {
        fn count(list: &[Node]) -> usize {
            list.iter()
                .map(|n| 1 + n.blocks.iter().map(|b| count(&b.steps)).sum::<usize>())
                .sum()
        }
        count(&self.steps)
    }

    /// What a box can name: the inputs as `inputs.name`, what the steps before bind, and inside a
    /// loop its item and `index`. A `while` condition also sees what its body binds, and a loop's
    /// result of each round what the lists inside the body bind too.
    pub fn names(&self, at: &Loc, key: Option<&str>) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for seen in self.scope(at, key) {
            let name = match seen {
                Seen::Input(n) => format!("inputs.{n}"),
                Seen::Step(loc) => match self.node(&loc).map(|n| n.bind.text.trim()) {
                    Some(b) if !b.is_empty() => b.to_owned(),
                    _ => continue,
                },
                Seen::Item(n) => n,
                Seen::Index => "index".to_owned(),
                Seen::Error => "error".to_owned(),
            };
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    /// What a box can use, said as a person would: "Output of: `ls`", not `files.stdout`. A step
    /// that does not keep its result under a name yet is offered too; using it gives it one.
    pub fn results(&self, at: &Loc, key: Option<&str>) -> Vec<Found> {
        let mut out = Vec::new();
        for seen in self.scope(at, key) {
            match seen {
                Seen::Input(n) => out.push(Found {
                    label: format!("Input: {n}"),
                    source: Source::Name(format!("inputs.{n}")),
                }),
                Seen::Item(n) => {
                    // Each field of the item too, so a condition can test one of them.
                    let fields = self.item_fields(at, &n);
                    out.push(Found {
                        label: format!("The current item ({n})"),
                        source: Source::Name(n.clone()),
                    });
                    out.extend(fields.into_iter().map(|f| Found {
                        label: format!("Field {} of the current item ({n})", f.name),
                        source: Source::Name(format!("{n}.{}", f.name)),
                    }));
                }
                Seen::Index => out.push(Found {
                    label: "Which round this is (from 0)".to_owned(),
                    source: Source::Name("index".to_owned()),
                }),
                Seen::Error => out.push(Found {
                    label: "What went wrong".to_owned(),
                    source: Source::Name("error".to_owned()),
                }),
                Seen::Step(loc) => {
                    let Some(node) = self.node(&loc) else {
                        continue;
                    };
                    if node.kind == WAIT {
                        continue;
                    }
                    let what = plain(&node.to_step("", &mut Vec::new()));
                    let shell = node.kind == TOOL && node.tool == crate::tools::SHELL;
                    let parts: &[(&str, &'static str)] = if shell {
                        &[("Output of", ".stdout"), ("Exit code of", ".exit_code")]
                    } else {
                        &[("Result of", "")]
                    };
                    for (what_it_is, suffix) in parts {
                        out.push(Found {
                            label: format!("{what_it_is}: {what}"),
                            source: Source::Step {
                                at: loc.clone(),
                                suffix: (*suffix).to_owned(),
                            },
                        });
                    }
                    // What the step answers with, or was found to hold, by name.
                    let fields: Vec<&str> = if node.takes_reply() && !node.reply.is_empty() {
                        node.reply
                            .iter()
                            .map(|r| r.name.text.trim())
                            .filter(|n| !n.is_empty())
                            .collect()
                    } else {
                        node.found.iter().map(|f| f.name.as_str()).collect()
                    };
                    for name in fields {
                        out.push(Found {
                            label: format!("Field {name} of: {what}"),
                            source: Source::Step {
                                at: loc.clone(),
                                suffix: format!(".{name}"),
                            },
                        });
                    }
                }
            }
        }
        // Two steps can read the same; the list needs each to be told apart.
        for i in 1..out.len() {
            let mut n = 1;
            let base = out[i].label.clone();
            while out[..i].iter().any(|f| f.label == out[i].label) {
                n += 1;
                out[i].label = format!("{base} ({n})");
            }
        }
        out
    }

    /// What the name being typed at the caret could become: the names a box can use, and after a
    /// dot the fields of what is before it (`mail.` offers `messages`, `message.` offers what one
    /// message holds). `refs` says where names may be typed: in `{{ }}` for text, anywhere in an
    /// expression.
    pub fn completions(
        &self,
        at: &Loc,
        key: Option<&str>,
        refs: Refs,
        text: &str,
        caret: usize,
    ) -> Option<Completion> {
        let head = text.get(..caret)?;
        let name_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        let from = head
            .char_indices()
            .rev()
            .find(|(_, c)| !name_char(*c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let typed = &head[from..];
        if !typed.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            return None;
        }
        let open = match refs {
            Refs::None => false,
            Refs::Bare => true,
            Refs::Braces => {
                let before = &head[..from];
                let opened = before.rfind("{{");
                opened.is_some() && opened > before.rfind("}}")
            }
        };
        if !open {
            return None;
        }
        let lower = typed.to_lowercase();
        let mut options: Vec<String> = self
            .names(at, key)
            .into_iter()
            .filter(|n| n.to_lowercase().starts_with(&lower))
            .collect();
        if let Some((base, _)) = typed.rsplit_once('.') {
            let path: Vec<&str> = base.split('.').collect();
            options.extend(
                self.fields_at_path(at, key, &path)
                    .into_iter()
                    .map(|f| format!("{base}.{}", f.name))
                    .filter(|n| n.to_lowercase().starts_with(&lower)),
            );
        }
        let mut unique: Vec<String> = Vec::new();
        for o in options {
            if o != typed && !unique.contains(&o) {
                unique.push(o);
            }
        }
        let mut options = unique;
        options.truncate(COMPLETIONS);
        (!options.is_empty()).then_some(Completion { from, options })
    }

    /// The fields of what `path` names, as a box at `at` sees it: a step's result by the name it
    /// keeps it under, or a loop's item, then deeper into what each field holds.
    fn fields_at_path(&self, at: &Loc, key: Option<&str>, path: &[&str]) -> Vec<Field> {
        let Some((root, rest)) = path.split_first() else {
            return Vec::new();
        };
        let seen = self.scope(at, key);
        let mut fields = if seen.iter().any(|s| matches!(s, Seen::Item(n) if n == root)) {
            self.item_fields(at, root)
        } else {
            seen.iter()
                .rev()
                .filter_map(|s| match s {
                    Seen::Step(loc) => self.node(loc),
                    _ => None,
                })
                .find(|n| n.bind.text.trim() == *root)
                .map(node_fields)
                .unwrap_or_default()
        };
        for name in rest {
            fields = fields
                .into_iter()
                .find(|f| f.name == *name)
                .map(|f| f.of)
                .unwrap_or_default();
        }
        fields
    }

    /// What one item of the loop that names its item `name` holds, from what the list it goes over
    /// was found to hold.
    fn item_fields(&self, at: &Loc, name: &str) -> Vec<Field> {
        let mut list = &self.steps;
        let mut place = Place::new();
        let mut found = None;
        for &(step, block) in &at.place {
            let Some(node) = list.get(step) else {
                break;
            };
            if node.kind == FOR_EACH && node.item_name() == name {
                found = Some(Loc {
                    place: place.clone(),
                    index: step,
                });
            }
            let Some(b) = node.blocks.get(block) else {
                break;
            };
            list = &b.steps;
            place.push((step, block));
        }
        let Some(loop_at) = found else {
            return Vec::new();
        };
        let over = self
            .node(&loop_at)
            .and_then(|n| n.field_at("over"))
            .map(|t| t.text.trim().to_owned())
            .unwrap_or_default();
        if over.is_empty()
            || !over
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            return Vec::new();
        }
        let path: Vec<&str> = over.split('.').collect();
        self.fields_at_path(&loop_at, Some("over"), &path)
    }

    /// What the step at `at` can use, nearest first: the results of the steps before it, a loop's
    /// item, the inputs.
    pub fn available(&self, at: &Loc) -> Vec<Avail> {
        let mut out: Vec<Avail> = Vec::new();
        for seen in self.scope(at, None) {
            out.push(match seen {
                Seen::Input(n) => Avail {
                    title: format!("Input: {n}"),
                    root: Root::Name(format!("inputs.{n}")),
                    fields: Vec::new(),
                },
                Seen::Item(n) => Avail {
                    title: format!("The current item ({n})"),
                    fields: self.item_fields(at, &n),
                    root: Root::Name(n),
                },
                Seen::Index => Avail {
                    title: "Which round this is (from 0)".to_owned(),
                    root: Root::Name("index".to_owned()),
                    fields: Vec::new(),
                },
                Seen::Error => Avail {
                    title: "What went wrong".to_owned(),
                    root: Root::Name("error".to_owned()),
                    fields: Vec::new(),
                },
                Seen::Step(loc) => {
                    let Some(node) = self.node(&loc) else {
                        continue;
                    };
                    if node.kind == WAIT {
                        continue;
                    }
                    Avail {
                        title: plain(&node.to_step("", &mut Vec::new())),
                        fields: node_fields(node),
                        root: Root::Step(loc),
                    }
                }
            });
        }
        out.reverse();
        out
    }

    /// The name a root is used by, giving a step's result a name if it has none.
    pub fn root_name(&mut self, root: &Root) -> Option<String> {
        match root {
            Root::Name(n) => Some(n.clone()),
            Root::Step(at) => self.resolve(&Source::Step {
                at: at.clone(),
                suffix: String::new(),
            }),
        }
    }

    /// The name a [`Found`] stands for, if it has one now.
    pub fn named(&self, source: &Source) -> Option<String> {
        match source {
            Source::Name(n) => Some(n.clone()),
            Source::Step { at, suffix } => {
                let bind = self.node(at)?.bind.text.trim();
                (!bind.is_empty()).then(|| format!("{bind}{suffix}"))
            }
        }
    }

    /// The name to put in a box for something it can use. A step with no name for its result is
    /// given one.
    pub fn resolve(&mut self, source: &Source) -> Option<String> {
        match source {
            Source::Name(n) => Some(n.clone()),
            Source::Step { at, suffix } => {
                let taken: Vec<String> = {
                    let mut all = Vec::new();
                    collect_binds(&self.steps, &mut all);
                    all
                };
                let node = self.node_mut(at)?;
                if node.bind.text.trim().is_empty() {
                    node.bind = TextEdit::new(fresh_name(node, &taken));
                }
                Some(format!("{}{suffix}", node.bind.text.trim()))
            }
        }
    }

    /// Sets an argument of a tool step to `text` (a choice from a list, or yes or no).
    pub fn set_param(&mut self, at: &Loc, key: &str, kind: ArgKind, text: &str) {
        if let Some(n) = self.node_mut(at) {
            n.params.insert(
                key.to_owned(),
                Param {
                    edit: TextEdit::new(text),
                    kind,
                },
            );
        }
    }

    /// Sets what an `if` or `while` looks at.
    pub fn set_condition_left(&mut self, at: &Loc, left: &str) {
        if let Some(c) = self.node_mut(at).and_then(|n| n.when.as_mut()) {
            c.left = left.to_owned();
        }
    }

    /// Sets how an `if` or `while` compares it.
    pub fn set_condition_op(&mut self, at: &Loc, op: Op) {
        if let Some(c) = self.node_mut(at).and_then(|n| n.when.as_mut()) {
            c.op = op;
        }
    }

    /// Turns a condition into the expression it says, to be edited as one.
    pub fn condition_as_expression(&mut self, at: &Loc) {
        if let Some(n) = self.node_mut(at) {
            let src = n.condition().unwrap_or_default();
            n.when = None;
            n.set_field("cond", src);
        }
    }

    /// Turns an expression back into "result, is, value", if it says that.
    pub fn condition_in_parts(&mut self, at: &Loc) -> bool {
        let Some(n) = self.node_mut(at) else {
            return false;
        };
        let src = n.condition().unwrap_or_default();
        if src.is_empty() {
            n.when = Some(Comparison::default());
            return true;
        }
        n.set_condition(&src);
        n.when.is_some()
    }
}

/// What a box at some place can reach, as the scope walk finds it.
/// Where something a step can use comes from.
#[derive(Clone, PartialEq, Debug)]
pub enum Root {
    /// A step's result, by the name it keeps it under (given one when first used).
    Step(Loc),
    /// A name that is there already: an input, a loop's item.
    Name(String),
}

/// One thing a step can use, with what it is known to hold, for the node window's input list.
#[derive(Clone, PartialEq, Debug)]
pub struct Avail {
    pub title: String,
    pub root: Root,
    pub fields: Vec<Field>,
}

/// What is typed at the caret, and how it could be finished.
#[derive(Clone, PartialEq, Debug)]
pub struct Completion {
    /// Where the name being typed starts (a byte offset); the caret is where it ends.
    pub from: usize,
    pub options: Vec<String>,
}

/// How many ways to finish a name are offered.
const COMPLETIONS: usize = 8;

/// The fields a step's result is known to have: a shell's two, what an AI step answers in, or what
/// was found by looking at a real result.
fn node_fields(node: &Node) -> Vec<Field> {
    if node.kind == TOOL && node.tool == crate::tools::SHELL {
        let field = |name: &str, kind| Field {
            name: name.to_owned(),
            kind,
            ..Field::default()
        };
        return vec![
            field("stdout", FieldKind::Text),
            field("exit_code", FieldKind::Number),
        ];
    }
    if node.takes_reply() && !node.reply.is_empty() {
        return node
            .reply
            .iter()
            .filter(|r| !r.name.text.trim().is_empty())
            .map(ReplyRow::field)
            .collect();
    }
    node.found.clone()
}

enum Seen {
    Input(String),
    Step(Loc),
    Item(String),
    Index,
    Error,
}

/// Something a box can use, as the list of results shows it.
#[derive(Clone, PartialEq, Debug)]
pub struct Found {
    pub label: String,
    pub source: Source,
}

/// What a [`Found`] puts in a box.
#[derive(Clone, PartialEq, Debug)]
pub enum Source {
    /// A name that is there already: an input, a loop's item, the name a step keeps its result as.
    Name(String),
    /// The result of a step, or a part of it (`.stdout`).
    Step { at: Loc, suffix: String },
}

/// A name for the result of `node`, from what it is, that none in `taken` is.
fn fresh_name(node: &Node, taken: &[String]) -> String {
    let base = match node.kind.as_str() {
        TOOL => match node.tool.as_str() {
            crate::tools::SHELL => "command",
            crate::web::NAME => "page",
            crate::files::READ => "file",
            _ => "tool",
        },
        GENERATE => "text",
        DECIDE => "choice",
        FLOW => "flow",
        _ => "result",
    };
    std::iter::once(base.to_owned())
        .chain((2..).map(|n| format!("{base}{n}")))
        .find(|n| !taken.contains(n))
        .unwrap_or_default()
}

fn collect_binds(list: &[Node], out: &mut Vec<String>) {
    for n in list {
        let b = n.bind.text.trim();
        if !b.is_empty() {
            out.push(b.to_owned());
        }
        for block in &n.blocks {
            collect_binds(&block.steps, out);
        }
    }
}

/// Gives `node` and the steps inside it ids no step has, and results under names no step uses.
fn renew(node: &mut Node, ids: &mut Vec<String>, binds: &mut Vec<String>) {
    let id = (1..)
        .map(|n| format!("step-{n}"))
        .find(|id| !ids.contains(id))
        .unwrap_or_default();
    ids.push(id.clone());
    node.id = TextEdit::new(id);
    let bind = node.bind.text.trim().to_owned();
    if !bind.is_empty() {
        let fresh = (2..)
            .map(|n| format!("{bind}_{n}"))
            .find(|b| !binds.contains(b))
            .unwrap_or_default();
        binds.push(fresh.clone());
        node.bind = TextEdit::new(fresh);
    }
    for block in &mut node.blocks {
        for inner in &mut block.steps {
            renew(inner, ids, binds);
        }
    }
}

fn collect_ids(list: &[Node], out: &mut Vec<String>) {
    for n in list {
        out.push(n.id.text.trim().to_owned());
        for b in &n.blocks {
            collect_ids(&b.steps, out);
        }
    }
}

/// How many steps a definition has, those inside containers counted.
pub fn step_count(def: &Definition) -> usize {
    let mut n = 0;
    each_step(&def.steps, &mut |_| n += 1);
    n
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn saved(v: Value) -> Saved {
        Saved {
            id: "w1".into(),
            name: "Daily".into(),
            goal: "Does it.".into(),
            definition: serde_json::from_value(v).unwrap(),
            created_at: 5,
            published: None,
        }
    }

    fn every_kind() -> Value {
        json!({
            "inputs": {
                "folder": {"type": "string", "description": "where", "default": "notes"},
                "n": {"type": "number", "default": 2},
                "loud": {"type": "boolean"}
            },
            "steps": [
                {"id": "ls", "kind": "tool", "tool": "shell", "bind": "files",
                 "args": {"command": "ls {{inputs.folder}}"},
                 "retries": 1, "backoff_ms": 10, "on_error": "continue", "notes": "What is there"},
                {"id": "ask", "kind": "decide", "question": "Any?", "options": ["yes", "no"],
                 "input": "{{files.stdout}}", "bind": "any"},
                {"id": "say", "kind": "generate", "instruction": "Say {{any}}"},
                {"id": "if", "kind": "if", "cond": "files.exit_code == 0", "bind": "r", "notes": "Only when ls worked",
                 "then": [{"id": "each", "kind": "for_each", "over": "files.stdout.split(\"\\n\")", "as": "name",
                           "on_error": "continue",
                           "steps": [{"id": "show", "kind": "tool", "tool": "shell", "args": {"command": "echo {{name}}"}}]}],
                 "else": [{"id": "none", "kind": "generate", "instruction": "empty"}]},
                {"id": "sw", "kind": "switch", "on": "inputs.folder",
                 "cases": [{"when": "\"notes\"", "steps": [{"id": "a", "kind": "set", "values": {"x": "1", "y": "inputs.n + 1"}, "bind": "made"}]},
                           {"when": "\"docs\"", "steps": [{"id": "b", "kind": "generate", "instruction": "b"}]}],
                 "default": [{"id": "d", "kind": "generate", "instruction": "d"}]},
                {"id": "wait", "kind": "while", "cond": "poll.exit_code != 0", "max": 5,
                 "steps": [{"id": "tick", "kind": "tool", "tool": "shell", "args": {"command": "check"}, "bind": "poll"}]},
                {"id": "safe", "kind": "try", "retries": 2, "backoff_ms": 500, "bind": "pushed",
                 "steps": [{"id": "push", "kind": "tool", "tool": "shell", "args": {"command": "git push"}}],
                 "catch": [{"id": "note", "kind": "generate", "instruction": "Push failed: {{error}}"}]},
                {"id": "sub", "kind": "flow", "workflow": "Weekly report", "bind": "report",
                 "inputs": {"folder": "{{inputs.folder}}"}},
                {"id": "calc", "kind": "code", "bind": "sum", "script": "let t = 0;\nfor i in [1, 2] { t += i; }\nt"},
                {"id": "ok", "kind": "wait", "approve": "Send {{sum}} on?"},
                {"id": "nap", "kind": "wait", "seconds": 3600},
                {"id": "both", "kind": "parallel", "on_error": "continue", "bind": "pair", "branches": [
                    {"name": "left", "steps": [{"id": "l", "kind": "tool", "tool": "shell", "args": {"command": "echo l"}}]},
                    {"name": "right", "steps": [{"id": "r", "kind": "generate", "instruction": "Say {{sum}}"}]}
                ]}
            ],
            "success": "All done."
        })
    }

    #[test]
    fn a_name_being_typed_is_finished_with_the_fields_of_what_it_reaches_into() {
        let e = Editor::from_saved(&saved(json!({
            "inputs": {"who": {"type": "string"}},
            "steps": [
                {"id": "find", "kind": "tool", "tool": "mcp__gmail__search", "bind": "mail",
                 "found": [{"name": "messages", "kind": "list",
                            "of": [{"name": "from"}, {"name": "subject"}, {"name": "snippet"}]}]},
                {"id": "each", "kind": "for_each", "over": "mail.messages", "as": "message",
                 "steps": [{"id": "say", "kind": "tool", "tool": "shell",
                            "args": {"command": "echo"}}]},
                {"id": "ls", "kind": "tool", "tool": "shell", "bind": "files",
                 "args": {"command": "ls"}},
                {"id": "end", "kind": "tool", "tool": "shell", "args": {"command": "echo"}}
            ]
        })));
        let inside = at(&[(1, 0)], 0);
        let finish = |at: &Loc, refs, typed: &str| {
            e.completions(at, None, refs, typed, typed.len())
                .map(|c| (c.from, c.options))
        };
        // In a loop's step: the item's fields, from what the list it goes over holds.
        assert_eq!(
            finish(&inside, Refs::Braces, "echo {{message.s"),
            Some((7, vec!["message.subject".into(), "message.snippet".into()]))
        );
        // A step's result, a field's own fields, a shell's two, and the inputs.
        assert_eq!(
            finish(&inside, Refs::Braces, "{{mail.").map(|c| c.1),
            Some(vec!["mail.messages".into()])
        );
        assert_eq!(
            finish(&inside, Refs::Bare, "mail.messages.fr").map(|c| c.1),
            Some(vec!["mail.messages.from".into()])
        );
        assert_eq!(
            finish(&at(&[], 3), Refs::Braces, "{{files.").map(|c| c.1),
            Some(vec!["files.stdout".into(), "files.exit_code".into()])
        );
        assert_eq!(
            finish(&inside, Refs::Bare, "inp").map(|c| c.1),
            Some(vec!["inputs.who".into()])
        );
        // Not offered: outside `{{ }}` in text, in plain text, after a finished name, or for what
        // is not yet made.
        assert_eq!(finish(&inside, Refs::Braces, "echo mail.m"), None);
        assert_eq!(finish(&inside, Refs::Braces, "{{mail.messages}} m"), None);
        assert_eq!(finish(&inside, Refs::None, "mail.m"), None);
        assert_eq!(finish(&inside, Refs::Bare, "message.subject"), None);
        assert_eq!(finish(&at(&[], 0), Refs::Bare, "files.s"), None);
        assert_eq!(finish(&inside, Refs::Bare, "1.5"), None);
    }

    #[test]
    fn no_kind_of_step_asks_for_a_name_for_its_result_when_it_is_added_or_run() {
        for kind in KINDS {
            // Anywhere: at the top, in a branch of an if, and twice, so names do not clash.
            let mut e = Editor::blank();
            e.add_at(&Vec::new(), 0, kind.kind).unwrap();
            e.add_at(&Vec::new(), 0, kind.kind).unwrap();
            e.add_at(&Vec::new(), 0, IF).unwrap();
            e.add_at(&vec![(0, 0)], 0, kind.kind).unwrap();
            e.check();
            for why in &e.problems {
                assert!(!why.contains("bind"), "{}: {}", kind.label, why);
            }
            let mut binds = Vec::new();
            collect_binds(&e.steps, &mut binds);
            let mut unique = binds.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(binds.len(), unique.len(), "{}: {binds:?}", kind.label);
        }
        // One cleared by hand is named again before a run.
        let mut e = Editor::blank();
        e.add_at(&Vec::new(), 0, DECIDE).unwrap();
        e.steps[0].bind = TextEdit::new("");
        e.name_required_results();
        assert_eq!(e.steps[0].bind.text, "choice");
    }

    #[test]
    fn a_workflow_goes_through_the_editor_and_comes_back_the_same() {
        let w = saved(every_kind());
        assert_eq!(validate(&w.definition), Ok(()));
        let e = Editor::from_saved(&w);
        let back = e.saved("w1", 5);
        assert_eq!(back, Ok(w));
        assert_eq!(
            step_count(
                &Editor::from_saved(&saved(every_kind()))
                    .definition()
                    .unwrap()
            ),
            23
        );
    }

    #[test]
    fn a_problem_in_a_box_or_in_the_whole_is_said_in_words() {
        let mut e = Editor::from_saved(&saved(every_kind()));
        e.steps[0].params.insert(
            "timeout_secs".into(),
            Param {
                edit: TextEdit::new("soon"),
                kind: ArgKind::Whole,
            },
        );
        let wait = 5;
        e.steps[wait].fields[1] = TextEdit::new("lots");
        e.steps[4].blocks[0].steps[0].fields[0] = TextEdit::new("no equals sign");
        e.inputs[2].default = TextEdit::new("two");
        e.steps[7].fields[1] = TextEdit::new("[1, 2]");
        e.name = TextEdit::new("");
        e.check();
        let p = e.problems.join("\n");
        for expected in [
            "The workflow needs a name.",
            "step 1 (\"ls\"): timeout_secs is a whole number",
            "step 6 (\"wait\"): the most rounds is a whole number",
            "step 5.1 (\"a\"): write each value as name = expression",
            "the default is not a number",
            "step 8 (\"sub\"): what to give is a JSON object",
        ] {
            assert!(p.contains(expected), "missing {expected:?} in:\n{p}");
        }
        // What the whole definition gets wrong is added: a misspelt name in an expression.
        let mut e = Editor::from_saved(&saved(every_kind()));
        e.steps[3].fields[0] = TextEdit::new("fles.exit_code == 0");
        e.check();
        assert!(
            e.problems.iter().any(|p| p.contains("fles")),
            "{:?}",
            e.problems
        );
        e.steps[3].fields[0] = TextEdit::new("files.exit_code == 0");
        e.check();
        assert!(e.problems.is_empty(), "{:?}", e.problems);
    }

    fn at(place: &[(usize, usize)], index: usize) -> Loc {
        Loc {
            place: place.to_vec(),
            index,
        }
    }

    #[test]
    fn steps_are_added_to_any_list_moved_and_removed_with_ids_that_are_never_reused() {
        let mut e = Editor::blank();
        e.add(&vec![], TOOL);
        e.add(&vec![], IF);
        e.add(&vec![(1, 0)], GENERATE);
        e.add(&vec![(1, 1)], SWITCH);
        e.add(&vec![(1, 1), (0, 0)], FOR_EACH);
        assert_eq!(e.steps[1].blocks[0].steps[0].id.text, "step-3");
        assert_eq!(
            e.steps[1].blocks[1].steps[0].blocks[0].steps[0].id.text,
            "step-5"
        );
        // A new tool step starts with a tool chosen; a switch with a case and its default.
        assert_eq!(e.steps[0].tool, "shell");
        assert_eq!(
            e.steps[1].blocks[1].steps[0]
                .blocks
                .iter()
                .map(|b| b.part)
                .collect::<Vec<_>>(),
            [Part::Case, Part::Default]
        );
        e.shift(&at(&[], 0), 1);
        assert_eq!(e.steps[0].kind, IF);
        e.shift(&at(&[], 0), -1);
        assert_eq!(e.steps[0].kind, IF, "the first cannot go up");
        e.shift(&at(&[], 1), 1);
        assert_eq!(e.steps[1].kind, TOOL, "the last cannot go down");
        e.remove(&at(&[], 1));
        e.add(&vec![(0, 0)], TOOL);
        assert_eq!(
            e.steps[0].blocks[0].steps[1].id.text, "step-1",
            "a freed id comes back, but none in use does"
        );
        e.remove(&at(&[(9, 9)], 0));
        e.add_case(&at(&[(0, 1)], 0));
        let sw = &e.steps[0].blocks[1].steps[0];
        assert_eq!(
            sw.blocks.iter().map(|b| b.part).collect::<Vec<_>>(),
            [Part::Case, Part::Case, Part::Default]
        );
        e.remove_case(&at(&[(0, 1)], 0), 2);
        e.remove_case(&at(&[(0, 1)], 0), 0);
        assert_eq!(e.steps[0].blocks[1].steps[0].blocks.len(), 2);
    }

    #[test]
    fn nothing_goes_after_an_if_or_switch_that_ends_its_list_but_before_and_inside_it_is_fine() {
        for kind in [IF, SWITCH] {
            let mut e = Editor::blank();
            e.add(&vec![], TOOL);
            e.add(&vec![], kind);
            assert!(e.ends_in_branch(&vec![]));
            assert_eq!(e.add_at(&vec![], 2, TOOL), None, "{kind}");
            assert_eq!(e.move_to(&at(&[], 0), &at(&[], 2)), Err(AFTER_BRANCH));
            assert_eq!(e.duplicate(&at(&[], 0), &at(&[], 2)), Err(AFTER_BRANCH));
            assert_eq!(e.steps.len(), 2, "{kind}: nothing was added or moved");
            assert!(e.add_at(&vec![], 1, TOOL).is_some(), "{kind}: before it");
            assert!(e.add_at(&vec![(2, 0)], 0, TOOL).is_some(), "{kind}: inside");
            // A workflow made before keeps the steps it has after one, and may add to them.
            let mut old = Editor::blank();
            old.add(&vec![], kind);
            old.steps.push(Node::new(TOOL, "x".into()));
            assert!(!old.ends_in_branch(&vec![]));
            assert!(
                old.add_at(&vec![], 2, TOOL).is_some(),
                "{kind}: made before"
            );
        }
    }

    #[test]
    fn a_box_can_be_found_again_by_where_it_is() {
        let mut e = Editor::from_saved(&saved(every_kind()));
        let inner = at(&[(3, 0)], 0);
        e.text_mut(&Target::Field(inner.clone(), 0)).unwrap().text = "[1]".into();
        assert_eq!(e.steps[3].blocks[0].steps[0].fields[0].text, "[1]");
        assert!(
            e.text_mut(&Target::When(at(&[], 4), 1))
                .unwrap()
                .text
                .contains("docs")
        );
        assert!(e.text_mut(&Target::Id(at(&[(7, 7)], 0))).is_none());
        assert_eq!(e.text_mut(&Target::InputName(0)).unwrap().text, "folder");
    }

    #[test]
    fn the_names_a_box_can_use_are_what_comes_before_it_and_what_its_loop_gives() {
        let e = Editor::from_saved(&saved(every_kind()));
        let top = e.names(&at(&[], 2), None);
        assert_eq!(
            top,
            ["inputs.folder", "inputs.loud", "inputs.n", "files", "any"]
        );
        // Inside the for_each: everything before the if, then the item under its own name.
        let inside = e.names(&at(&[(3, 0)], 0), None);
        assert!(
            inside.contains(&"files".to_owned()) && inside.contains(&"any".to_owned()),
            "{inside:?}"
        );
        assert!(
            !inside.contains(&"r".to_owned()),
            "the if's own bind is not yet there"
        );
        let body = e.names(&at(&[(3, 0), (0, 0)], 0), None);
        assert!(
            body.ends_with(&["name".to_owned(), "index".to_owned()]),
            "{body:?}"
        );
        // A while's condition also sees what its body binds.
        let cond = e.names(&at(&[], 5), Some("cond"));
        assert!(
            cond.contains(&"poll".to_owned()) && cond.contains(&"index".to_owned()),
            "{cond:?}"
        );
        assert!(!e.names(&at(&[], 5), None).contains(&"poll".to_owned()));
        // A branch sees what comes before the step, not its sibling branches.
        let left = e.names(&at(&[(11, 0)], 0), None);
        assert!(left.contains(&"sum".to_owned()), "{left:?}");
        // Only what runs after a try fails can see its error.
        assert!(
            !e.names(&at(&[(6, 0)], 0), None)
                .contains(&"error".to_owned())
        );
        assert!(
            e.names(&at(&[(6, 1)], 0), None)
                .contains(&"error".to_owned())
        );
    }

    #[test]
    fn branches_are_added_and_removed_and_each_is_a_list_of_steps() {
        let mut e = Editor::blank();
        e.add(&vec![], PARALLEL);
        assert_eq!(
            e.steps[0].blocks.len(),
            2,
            "a new parallel step starts with two"
        );
        e.add_branch(&at(&[], 0));
        e.add(&vec![(0, 2)], GENERATE);
        assert_eq!(e.steps[0].blocks[2].steps.len(), 1);
        e.remove_branch(&at(&[], 0), 0);
        assert_eq!(e.steps[0].blocks.len(), 2);
        assert_eq!(
            e.steps[0].blocks[1].steps.len(),
            1,
            "what was the third is the second"
        );
        // Only a parallel step has branches.
        e.add(&vec![], TOOL);
        e.add_branch(&at(&[], 1));
        assert!(e.steps[1].blocks.is_empty());
    }

    fn ids(e: &Editor, place: &[(usize, usize)]) -> Vec<String> {
        let mut list = &e.steps;
        for &(step, block) in place {
            list = &list[step].blocks[block].steps;
        }
        list.iter().map(|n| n.id.text.clone()).collect()
    }

    fn tool(id: &str) -> Value {
        json!({"id": id, "kind": "tool", "tool": "shell", "args": {"command": "x"}})
    }

    fn tree() -> Editor {
        Editor::from_saved(&saved(json!({"steps": [
            tool("a"), tool("b"),
            {"id": "i", "kind": "if", "cond": "true", "then": [tool("t1"), tool("t2")], "else": [tool("e1")]},
            tool("c")
        ]})))
    }

    #[test]
    fn a_step_moves_within_its_list_and_into_and_out_of_frames_with_the_indexes_right() {
        // `to` is a position counted as the lists are now: before step 3 of the top list is 3.
        let mut e = tree();
        let moved = e.move_to(&at(&[], 0), &at(&[], 3)).unwrap();
        assert_eq!(
            (ids(&e, &[]), moved),
            (["b", "i", "a", "c"].map(String::from).to_vec(), at(&[], 2))
        );
        // Into the then list, between t1 and t2: the frame moved up one by taking b... a was first.
        let mut e = tree();
        let moved = e.move_to(&at(&[], 0), &at(&[(2, 0)], 1)).unwrap();
        assert_eq!(ids(&e, &[(1, 0)]), ["t1", "a", "t2"]);
        assert_eq!(
            moved,
            at(&[(1, 0)], 1),
            "the frame is step 1 once a has left"
        );
        assert_eq!(ids(&e, &[]), ["b", "i", "c"]);
        // Out of a frame, to the top, before the last step.
        let mut e = tree();
        let moved = e.move_to(&at(&[(2, 0)], 1), &at(&[], 3)).unwrap();
        assert_eq!(
            (ids(&e, &[]), moved),
            (
                ["a", "b", "i", "t2", "c"].map(String::from).to_vec(),
                at(&[], 3)
            )
        );
        assert_eq!(ids(&e, &[(2, 0)]), ["t1"]);
        // Across frames: from the else list into the then list.
        let mut e = tree();
        e.move_to(&at(&[(2, 1)], 0), &at(&[(2, 0)], 0)).unwrap();
        assert_eq!(
            (ids(&e, &[(2, 0)]), ids(&e, &[(2, 1)])),
            (["e1", "t1", "t2"].map(String::from).to_vec(), vec![])
        );
    }

    #[test]
    fn a_step_cannot_go_inside_itself_and_a_move_that_changes_nothing_is_not_remembered() {
        let mut e = tree();
        let err = e.move_to(&at(&[], 2), &at(&[(2, 0)], 0)).unwrap_err();
        assert!(err.contains("inside itself"), "{err}");
        assert_eq!(e.undoes(), None, "nothing happened");
        // Where it already is: before itself, or just after.
        for to in [at(&[], 1), at(&[], 2)] {
            assert_eq!(e.move_to(&at(&[], 1), &to), Ok(at(&[], 1)));
        }
        assert_eq!(e.undoes(), None);
        assert!(e.move_to(&at(&[], 9), &at(&[], 0)).is_err());
        assert!(e.move_to(&at(&[], 0), &at(&[], 9)).is_err());
        assert!(e.move_to(&at(&[], 0), &at(&[(7, 0)], 0)).is_err());
    }

    #[test]
    fn changes_to_the_steps_can_be_undone_and_done_again_and_a_new_change_ends_the_redo() {
        let mut e = tree();
        let before = ids(&e, &[]);
        e.add_at(&vec![], 1, "set").unwrap();
        e.remove(&at(&[], 0));
        e.move_to(&at(&[], 0), &at(&[], 3)).unwrap();
        assert_eq!(e.undoes(), Some("Move step"));
        assert_eq!(e.undo().as_deref(), Some("Move step"));
        assert_eq!(e.undo().as_deref(), Some("Delete step"));
        assert_eq!(e.redoes(), Some("Delete step"));
        assert_eq!(e.undo().as_deref(), Some("Add step"));
        assert_eq!(ids(&e, &[]), before, "back to the start");
        assert_eq!(e.undo(), None);
        assert_eq!(e.redo().as_deref(), Some("Add step"));
        assert_eq!(e.steps.len(), 5);
        // A new change after an undo forgets what was undone.
        e.undo();
        e.remove(&at(&[], 3));
        assert_eq!(e.redoes(), None);
        // Every kind of structural change is one step of history, and one that does nothing (a
        // case added to something that is not a switch) is none.
        let mut e = tree();
        e.add_case(&at(&[], 2));
        e.shift(&at(&[], 0), 1);
        e.duplicate(&at(&[], 0), &at(&[], 0)).unwrap();
        let mut seen = Vec::new();
        while let Some(what) = e.undo() {
            seen.push(what);
        }
        assert_eq!(seen, ["Duplicate step", "Move step"]);
    }

    #[test]
    fn a_copy_has_ids_and_result_names_of_its_own_all_through() {
        let mut e = Editor::from_saved(&saved(json!({"steps": [
            {"id": "step-1", "kind": "for_each", "over": "[1]", "bind": "all",
             "steps": [{"id": "step-2", "kind": "tool", "tool": "shell", "args": {"command": "x"}, "bind": "out"}]}
        ]})));
        let copy = e.duplicate(&at(&[], 0), &at(&[], 1)).unwrap();
        assert_eq!(copy, at(&[], 1));
        let (a, b) = (&e.steps[0], &e.steps[1]);
        assert_eq!(
            (b.id.text.as_str(), b.bind.text.as_str()),
            ("step-3", "all_2")
        );
        assert_eq!(
            (
                b.blocks[0].steps[0].id.text.as_str(),
                b.blocks[0].steps[0].bind.text.as_str()
            ),
            ("step-4", "out_2")
        );
        assert_eq!(a.id.text, "step-1", "the original is untouched");
        // Copied again, the names go on from where they are.
        e.duplicate(&at(&[], 0), &at(&[], 2)).unwrap();
        assert_eq!(e.steps[2].bind.text, "all_3");
        assert!(e.definition().is_ok(), "{:?}", e.definition().err());
    }

    #[test]
    fn a_step_is_added_at_a_position() {
        let mut e = tree();
        let at_two = e.add_at(&vec![], 2, "generate").unwrap();
        assert_eq!((at_two, e.steps[2].kind.as_str()), (at(&[], 2), "generate"));
        let inner = e.add_at(&vec![(3, 1)], 9, "set").unwrap();
        assert_eq!(inner, at(&[(3, 1)], 1), "past the end is the end");
        assert_eq!(e.add_at(&vec![(8, 0)], 0, "set"), None);
    }

    #[test]
    fn a_tools_arguments_are_boxes_of_the_kind_each_is_and_come_back_as_what_they_were() {
        let e = Editor::from_saved(&saved(json!({"steps": [
            {"id": "a", "kind": "tool", "tool": "shell",
             "args": {"command": "ls -1", "timeout_secs": 5, "background": true, "env": {"A": "1"}}}
        ]})));
        let p = &e.steps[0].params;
        assert_eq!(p["command"].edit.text, "ls -1");
        assert_eq!(
            (p["command"].kind, p["timeout_secs"].kind),
            (ArgKind::Text, ArgKind::Whole)
        );
        assert_eq!(
            (p["background"].edit.text.as_str(), p["background"].kind),
            ("true", ArgKind::Flag)
        );
        assert_eq!(p["env"].kind, ArgKind::Json);
        let def = e.definition().unwrap();
        assert_eq!(
            def.steps[0].args.clone().unwrap(),
            json!({"command": "ls -1", "timeout_secs": 5, "background": true, "env": {"A": "1"}})
                .as_object()
                .unwrap()
                .clone()
        );
        // A number that holds a reference stays text until the step runs; nothing typed is nothing.
        let mut e = e;
        let here = at(&[], 0);
        e.text_mut(&Target::Param(
            here.clone(),
            "timeout_secs".into(),
            ArgKind::Whole,
        ))
        .unwrap()
        .text = "{{inputs.n}}".into();
        e.text_mut(&Target::Param(
            here.clone(),
            "background".into(),
            ArgKind::Flag,
        ))
        .unwrap()
        .text = String::new();
        let args = e.steps[0].to_step("1", &mut Vec::new()).args.unwrap();
        assert_eq!(args["timeout_secs"], "{{inputs.n}}");
        assert!(!args.contains_key("background"));
        // A box made by typing in it has the kind it was opened as.
        e.text_mut(&Target::Param(here, "offset".into(), ArgKind::Whole))
            .unwrap()
            .text = "3".into();
        assert_eq!(
            e.steps[0].to_step("1", &mut Vec::new()).args.unwrap()["offset"],
            3
        );
    }

    #[test]
    fn the_arguments_a_tool_takes_come_from_its_schema_with_what_it_needs_first() {
        let schema = json!({"type": "object", "properties": {
            "reason": {"type": "string", "description": "Why.\nMore."},
            "limit": {"type": "integer"},
            "path": {"type": "string"},
            "mode": {"type": "string", "enum": ["a", "b"]},
            "all": {"type": "boolean"},
            "tags": {"type": "array"}
        }, "required": ["path", "mode"]});
        let got = params_of(&schema);
        let keys: Vec<&str> = got.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(&keys[..2], ["path", "mode"], "{keys:?}");
        let of = |k: &str| got.iter().find(|p| p.key == k).unwrap();
        assert_eq!(
            (of("path").label.as_str(), of("path").required),
            ("Path", true)
        );
        assert_eq!(of("reason").about, "Why.");
        // The full description is kept for the form, on one line.
        assert_eq!(of("reason").help, "Why. More.");
        assert_eq!(of("limit").help, "");
        assert_eq!(of("limit").kind, ArgKind::Whole);
        assert_eq!(of("all").kind, ArgKind::Flag);
        assert_eq!((of("tags").kind, of("tags").lines), (ArgKind::Json, 3));
        assert_eq!(of("mode").options, ["a", "b"]);
        assert!(params_of(&json!({})).is_empty());
    }

    #[test]
    fn a_result_is_offered_in_words_and_a_step_that_keeps_none_gets_a_name_when_one_is_used() {
        let mut e = Editor::from_saved(&saved(json!({
            "inputs": {"folder": {"type": "string"}},
            "steps": [
                {"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "ls"}},
                {"id": "b", "kind": "tool", "tool": "shell", "bind": "files", "args": {"command": "ls"}},
                {"id": "w", "kind": "wait", "seconds": 1},
                {"id": "g", "kind": "generate", "instruction": "x"},
                {"id": "z", "kind": "tool", "tool": "shell", "args": {"command": "ls"}}
            ]
        })));
        let here = at(&[], 4);
        let found = e.results(&here, None);
        let labels: Vec<&str> = found.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels[0], "Input: folder");
        assert!(labels.contains(&"Output of: Run ls"));
        assert!(labels.contains(&"Exit code of: Run ls (2)"), "{labels:?}");
        assert!(
            labels
                .iter()
                .any(|l| l.starts_with("Result of: Ask the AI"))
        );
        assert!(
            !labels.iter().any(|l| l.contains("Wait")),
            "a wait gives nothing"
        );
        let mut unique = labels.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), labels.len(), "each can be told apart");
        // The first has no name for its result: using it gives it one, and the same again is the same.
        let first = found
            .iter()
            .find(|f| f.label == "Output of: Run ls")
            .unwrap();
        assert_eq!(e.named(&first.source), None);
        assert_eq!(e.resolve(&first.source).as_deref(), Some("command.stdout"));
        assert_eq!(e.steps[0].bind.text, "command");
        assert_eq!(e.resolve(&first.source).as_deref(), Some("command.stdout"));
        assert_eq!(e.named(&first.source).as_deref(), Some("command.stdout"));
        // The second keeps the name it has. A name already taken is not given again.
        let named = found.iter().find(|f| f.label == "Output of: Run ls (2)");
        assert_eq!(
            e.resolve(&named.unwrap().source).as_deref(),
            Some("files.stdout")
        );
        let last = e.results(&at(&[], 4), None);
        let third = last
            .iter()
            .find(|f| f.label.starts_with("Result of: Ask the AI"))
            .unwrap();
        assert_eq!(e.resolve(&third.source).as_deref(), Some("text"));
        // What a box could name is unchanged by any of this.
        assert_eq!(
            e.names(&here, None),
            ["inputs.folder", "command", "files", "text"]
        );
    }

    #[test]
    fn the_fields_a_step_answers_with_or_was_found_to_hold_are_offered_by_name_after_it() {
        let mut e = Editor::blank();
        e.add(&vec![], GENERATE);
        e.add(&vec![], TOOL);
        e.steps[0].reply = vec![ReplyRow {
            name: TextEdit::new("score"),
            kind: FieldKind::Number,
            ..ReplyRow::default()
        }];
        e.steps[1].found = vec![Field {
            name: "stdout".into(),
            kind: FieldKind::Text,
            ..Field::default()
        }];
        e.add(&vec![], GENERATE);
        let here = at(&[], 2);
        let labels: Vec<String> = e
            .results(&here, None)
            .into_iter()
            .map(|f| f.label)
            .collect();
        assert!(
            labels.iter().any(|l| l.starts_with("Field score of: ")),
            "{labels:?}"
        );
        assert!(
            labels.iter().any(|l| l.starts_with("Field stdout of: ")),
            "{labels:?}"
        );
        // What was found is kept in the saved step and comes back.
        let step = e.steps[1].to_step("2", &mut Vec::new());
        assert_eq!(step.found.len(), 1);
        assert_eq!(Node::from_step(&step).found[0].name, "stdout");
        // Using one names the result and reaches into it.
        let found = e
            .results(&here, None)
            .into_iter()
            .find(|f| f.label.starts_with("Field score of: "))
            .unwrap();
        assert!(e.resolve(&found.source).unwrap().ends_with(".score"));
    }

    #[test]
    fn inside_a_loop_each_field_of_the_current_item_can_be_chosen_on_its_own() {
        let w = Saved {
            id: "w".into(),
            name: "Email to Crm".into(),
            goal: String::new(),
            definition: serde_json::from_value(serde_json::json!({"steps": [
                {"id": "s", "kind": "tool", "tool": "mcp__gmail__search", "bind": "mail",
                 "args": {"query": "is:unread"},
                 "found": [{"name": "messages", "kind": "list",
                            "of": [{"name": "subject", "kind": "text"}, {"name": "from", "kind": "text"}]}]},
                {"id": "l", "kind": "for_each", "over": "mail.messages", "steps": [
                    {"id": "i", "kind": "if", "cond": "true",
                     "then": [{"id": "t", "kind": "tool", "tool": "shell", "args": {"command": "x"}}]}]}
            ]}))
            .unwrap(),
            created_at: 0,
            published: None,
        };
        let mut e = Editor::from_saved(&w);
        let found = e.results(&at(&[(1, 0)], 0), Some("cond"));
        let subject = found
            .iter()
            .find(|f| f.label == "Field subject of the current item (item)")
            .unwrap_or_else(|| panic!("{:?}", found.iter().map(|f| &f.label).collect::<Vec<_>>()));
        assert_eq!(e.resolve(&subject.source).unwrap(), "item.subject");
        assert!(
            found
                .iter()
                .any(|f| f.label == "Field from of the current item (item)")
        );
    }

    #[test]
    fn an_ai_step_keeps_the_fields_it_answers_with_in_order() {
        let mut e = Editor::blank();
        e.add(&vec![], GENERATE);
        e.steps[0].reply = vec![
            ReplyRow {
                name: TextEdit::new(" score "),
                kind: FieldKind::Number,
                ..ReplyRow::default()
            },
            ReplyRow {
                name: TextEdit::new("tags"),
                kind: FieldKind::List,
                ..ReplyRow::default()
            },
        ];
        let step = e.steps[0].to_step("1", &mut Vec::new());
        let got: Vec<(&str, FieldKind)> = step
            .reply
            .iter()
            .map(|f| (f.name.as_str(), f.kind))
            .collect();
        assert_eq!(
            got,
            [("score", FieldKind::Number), ("tags", FieldKind::List)]
        );
        assert_eq!(Node::from_step(&step).reply[1].kind, FieldKind::List);
    }

    #[test]
    fn a_switch_remembers_whether_it_runs_every_case_that_matches() {
        let mut e = Editor::blank();
        e.add(&vec![], SWITCH);
        assert!(!e.steps[0].all);
        e.steps[0].all = true;
        let step = e.steps[0].to_step("1", &mut Vec::new());
        assert!(step.all);
        assert!(Node::from_step(&step).all);
        e.steps[0].all = false;
        assert!(!e.steps[0].to_step("1", &mut Vec::new()).all);
    }

    #[test]
    fn a_condition_said_in_parts_is_the_expression_it_stands_for_and_reads_back_as_parts() {
        let mut e = Editor::blank();
        e.add(&vec![], IF);
        let here = at(&[], 0);
        // Nothing chosen yet: no condition.
        assert_eq!(e.steps[0].condition(), None);
        assert!(e.definition().is_err());
        e.set_condition_left(&here, "files.stdout");
        e.set_condition_op(&here, Op::Contains);
        e.text_mut(&Target::Right(here.clone())).unwrap().text = "pdf".into();
        assert_eq!(
            e.steps[0].condition().as_deref(),
            Some("files.stdout.trimmed().contains(\"pdf\")")
        );
        // Saved and opened again it is in parts.
        let def = e.definition();
        let step = e.steps[0].to_step("1", &mut Vec::new());
        let again = Node::from_step(&step);
        let parts = |n: &Node| {
            n.when
                .as_ref()
                .map(|c| (c.left.clone(), c.op, c.right.text.clone()))
        };
        assert_eq!(parts(&again), parts(&e.steps[0]), "{def:?}");
        assert!(parts(&again).is_some());
        // As an expression it can be written freely; one of another shape has no parts to go back to.
        e.condition_as_expression(&here);
        assert!(e.steps[0].when.is_none());
        e.text_mut(&Target::Field(here.clone(), 0)).unwrap().text = "a > 1 && b".into();
        assert!(!e.condition_in_parts(&here));
        assert_eq!(e.steps[0].condition().as_deref(), Some("a > 1 && b"));
        e.text_mut(&Target::Field(here.clone(), 0)).unwrap().text = "x.trimmed() != \"\"".into();
        assert!(e.condition_in_parts(&here));
        assert_eq!(e.steps[0].when.as_ref().unwrap().op, Op::IsNotEmpty);
    }

    #[test]
    fn a_message_trigger_is_typed_and_comes_back_as_it_was_saved() {
        use crate::workflow::definition::{Heard, Senders};
        let mut e = Editor::from_saved(&saved(every_kind()));
        e.trigger.set_kind(TriggerKind::Message, 1_000);
        e.trigger.message.channel = "slack".into();
        e.trigger.message.from = Senders::Anyone;
        e.trigger.message.heard = Heard::All;
        e.trigger.chats = TextEdit::new(" C1 \n\n#general ");
        e.trigger.when = TextEdit::new(" message.text.len() > 3 ");
        e.trigger
            .inputs
            .insert("folder".into(), TextEdit::new("inbox"));
        let def = e.definition().unwrap();
        let Trigger::Message(m) = &def.trigger else {
            panic!("not a message trigger: {:?}", def.trigger);
        };
        assert_eq!(m.channel, "slack");
        assert_eq!(m.chats, ["C1", "#general"]);
        assert_eq!(m.when, "message.text.len() > 3");
        assert_eq!(m.inputs, *json!({"folder": "inbox"}).as_object().unwrap());

        let mut w = saved(every_kind());
        w.definition = def.clone();
        let again = Editor::from_saved(&w);
        assert_eq!(again.trigger.kind, TriggerKind::Message);
        assert_eq!(again.definition().unwrap().trigger, def.trigger);

        // A newer Oido's trigger is saved back untouched until another is chosen.
        let newer = json!({"webhook": {"path": "/x"}});
        w.definition.trigger = Trigger::Newer(newer.clone());
        let mut kept = Editor::from_saved(&w);
        assert_eq!(kept.trigger.kind, TriggerKind::Newer);
        assert_eq!(kept.definition().unwrap().trigger, Trigger::Newer(newer));
        kept.trigger.set_kind(TriggerKind::Manual, 1_000);
        assert_eq!(kept.definition().unwrap().trigger, Trigger::Manual);
    }

    #[test]
    fn a_schedule_trigger_is_typed_checked_and_comes_back_as_it_was_saved() {
        let mut e = Editor::from_saved(&saved(every_kind()));
        assert_eq!(e.trigger.kind, TriggerKind::Manual);
        assert_eq!(e.definition().unwrap().trigger, Trigger::Manual);

        // Choosing a schedule makes it daily at 09:00 until the boxes say otherwise.
        e.trigger.set_kind(TriggerKind::Schedule, 1_000);
        e.trigger.timing.at = TextEdit::new("07:30");
        e.trigger
            .inputs
            .insert("folder".into(), TextEdit::new(" inbox "));
        // A value for something that is not an input, or left empty, is not kept.
        e.trigger.inputs.insert("gone".into(), TextEdit::new("x"));
        e.trigger.inputs.insert("n".into(), TextEdit::new(" "));
        let def = e.definition().unwrap();
        let Trigger::Schedule { timing, inputs } = &def.trigger else {
            panic!("not a schedule: {:?}", def.trigger);
        };
        assert_eq!(timing.describe(&chrono::Utc), "every day at 07:30");
        assert_eq!(
            inputs,
            json!({"folder": "inbox"}).as_object().unwrap(),
            "only the workflow's own inputs, as typed"
        );

        // Saved and opened again, it is the same boxes and reads the same.
        let mut w = saved(every_kind());
        w.definition = def.clone();
        let again = Editor::from_saved(&w);
        assert_eq!(again.trigger.kind, TriggerKind::Schedule);
        assert_eq!(again.definition().unwrap().trigger, def.trigger);

        // An "every" schedule keeps its grid: reading twice gives one timing.
        e.trigger.timing.when = crate::schedules::form::When::Every;
        e.trigger.timing.every = TextEdit::new("15");
        let (a, b) = (e.definition().unwrap(), e.definition().unwrap());
        assert_eq!(a.trigger, b.trigger);

        // What cannot be read is said, and back to manual there is nothing to say.
        e.trigger.timing.every = TextEdit::new("soon");
        let why = e.definition().unwrap_err().join(" ");
        assert!(why.contains("trigger") && why.contains("minutes"), "{why}");
        e.trigger.set_kind(TriggerKind::Manual, 1_000);
        assert_eq!(e.definition().unwrap().trigger, Trigger::Manual);
    }

    #[test]
    fn get_date_and_get_time_add_clock_tool_steps_shown_by_those_names() {
        use crate::workflow::clock::{DATE, TIME};
        for (kind, label) in [(DATE, "Get Date"), (TIME, "Get Time")] {
            assert_eq!(kind_named(label), Some(kind));
            let n = Node::new(kind, "c1".into());
            assert_eq!((n.kind.as_str(), n.tool.as_str()), (TOOL, kind));
            assert_eq!(n.label(), label);
            assert!(crate::workflow::definition::is_step_tool(kind));
        }
    }

    #[test]
    fn ask_an_agent_adds_a_step_that_hands_a_task_over_and_is_shown_by_that_name() {
        let n = Node::new(AGENT, "a1".into());
        assert_eq!(
            (n.kind.as_str(), n.tool.as_str()),
            (TOOL, crate::tools::DELEGATE)
        );
        assert_eq!(n.label(), "AI Agent");
        assert_eq!(kind_named("AI Agent"), Some(AGENT));
        assert_eq!(Node::new(TOOL, "t1".into()).label(), "Tool");

        // Saved and opened again it is still that: a tool step naming the delegate tool.
        let mut e = Editor::blank();
        e.name = TextEdit::new("Hand over");
        e.steps.push(n);
        e.set_param(
            &Loc {
                place: Vec::new(),
                index: 0,
            },
            "agent",
            ArgKind::Text,
            "Ann",
        );
        let step = e.steps[0].to_step("1", &mut Vec::new());
        assert_eq!(step.tool.as_deref(), Some(crate::tools::DELEGATE));
        assert_eq!(Node::from_step(&step).label(), "AI Agent");
    }

    #[test]
    fn a_new_workflow_is_named_with_the_next_number_not_taken_and_the_name_can_be_changed() {
        assert_eq!(new_workflow_name([]), "My workflow");
        assert_eq!(new_workflow_name(["Tidy downloads"]), "My workflow");
        assert_eq!(new_workflow_name(["My workflow"]), "My workflow 2");
        assert_eq!(
            new_workflow_name(["my WORKFLOW", "My workflow 2"]),
            "My workflow 3"
        );
        assert_eq!(
            new_workflow_name(["My workflow", "My workflow 3"]),
            "My workflow 2"
        );
        let mut e = Editor::blank_named(["My workflow"]);
        assert_eq!(e.name.text, "My workflow 2");
        e.name = TextEdit::new("Weekly report");
        assert_eq!(e.name.text, "Weekly report");
    }

    #[test]
    fn running_as_far_as_a_step_leaves_out_and_does_not_check_what_comes_after() {
        let e = Editor::from_saved(&saved(json!({"steps": [
            {"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "ls"}},
            {"id": "each", "kind": "for_each", "over": "[1, 2]", "steps": [
                {"id": "ok", "kind": "tool", "tool": "shell", "args": {"command": "echo"}},
                {"id": "later", "kind": "tool"}
            ]},
            {"id": "last", "kind": "tool"}
        ]})));
        assert!(
            e.definition().is_err(),
            "the whole workflow is not finished"
        );
        let at = |place: Vec<(usize, usize)>, index| Loc { place, index };
        let first = e.definition_through(&at(Vec::new(), 0)).unwrap();
        assert_eq!(first.steps.len(), 1);
        // A step inside a loop: the loop, with the step last in it and nothing after it.
        let inner = e.definition_through(&at(vec![(1, 0)], 0)).unwrap();
        assert_eq!(inner.steps.len(), 2);
        assert_eq!(inner.steps[1].steps.len(), 1);
        assert_eq!(inner.steps[1].steps[0].id, "ok");
        // A step that is not finished is said so, by what is wrong with it.
        let bad = e.definition_through(&at(vec![(1, 0)], 1)).unwrap_err();
        assert!(bad.iter().any(|p| p.contains("needs a tool")), "{bad:?}");
    }

    #[test]
    fn a_step_in_a_branch_or_a_loop_runs_alone_though_the_rest_needs_what_is_cut() {
        let e = Editor::from_saved(&saved(json!({"steps": [
            {"id": "both", "kind": "parallel", "bind": "r", "branches": [
                {"name": "mail", "steps": [{"id": "m", "kind": "tool", "tool": "shell", "args": {"command": "a"}}]},
                {"name": "cal", "steps": [{"id": "c", "kind": "tool", "tool": "shell", "args": {"command": "b"}}]}
            ]},
            {"id": "each", "kind": "for_each", "over": "[1]", "collect": "kept", "steps": [
                {"id": "first", "kind": "tool", "tool": "shell", "args": {"command": "c"}},
                {"id": "keep", "kind": "tool", "tool": "shell", "bind": "kept", "args": {"command": "d"}}
            ]},
            {"id": "pick", "kind": "if", "cond": "true", "then": [
                {"id": "yes", "kind": "tool", "tool": "shell", "args": {"command": "e"}}
            ], "else": [
                {"id": "no", "kind": "tool", "tool": "shell", "args": {"command": "f"}}
            ]}
        ]})));
        let at = |place: Vec<(usize, usize)>, index| Loc { place, index };
        // Only the branch the step is in runs; the other is not emptied into a fault.
        let cal = e.definition_through(&at(vec![(0, 1)], 0)).unwrap();
        assert_eq!(cal.steps[0].branches.len(), 1);
        assert_eq!(cal.steps[0].branches[0].name, "cal");
        // A loop cut short gives what its last step gave, not what a cut step was to make.
        let first = e.definition_through(&at(vec![(1, 0)], 0)).unwrap();
        assert_eq!(first.steps[1].collect.as_deref().unwrap_or(""), "");
        let whole = e.definition_through(&at(vec![(1, 0)], 1)).unwrap();
        assert_eq!(whole.steps[1].collect.as_deref(), Some("kept"));
        // A step in the else of an if.
        assert!(e.definition_through(&at(vec![(2, 1)], 0)).is_ok());
    }

    #[test]
    fn a_draft_keeps_a_workflow_that_is_not_fit_to_run_and_a_step_starts_from_the_one_before() {
        let e = Editor::from_saved(&saved(json!({"steps": [
            {"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "ls"}},
            {"id": "each", "kind": "for_each", "over": "[1]", "steps": [
                {"id": "first", "kind": "tool"},
                {"id": "second", "kind": "tool"}
            ]},
            {"id": "last", "kind": "tool"}
        ]})));
        assert!(e.definition().is_err());
        let kept = e.draft("w9", 5);
        assert_eq!((kept.id.as_str(), kept.created_at), ("w9", 5));
        assert_eq!(kept.definition.steps.len(), 3, "nothing is dropped");
        assert_eq!(kept.definition.steps[1].steps.len(), 2);
        let at = |place: Vec<(usize, usize)>, index| Loc { place, index };
        assert_eq!(e.step_before(&at(vec![], 2)), Some(at(vec![], 1)));
        assert_eq!(
            e.step_before(&at(vec![(1, 0)], 1)),
            Some(at(vec![(1, 0)], 0))
        );
        // The first step in a loop starts from what is before the loop; the first of all has none.
        assert_eq!(e.step_before(&at(vec![(1, 0)], 0)), Some(at(vec![], 0)));
        assert_eq!(e.step_before(&at(vec![], 0)), None);
    }

    #[test]
    fn an_empty_box_says_what_it_is_for() {
        let e = Editor::from_saved(&saved(json!({"steps": [
            {"id": "each", "kind": "for_each", "steps": []},
            {"id": "if", "kind": "if"}
        ]})));
        let bad = e.definition().unwrap_err().join("\n");
        assert!(bad.contains("it needs the list to repeat over"), "{bad}");
        assert!(bad.contains("it needs a condition"), "{bad}");
        assert!(!bad.contains("a over"), "{bad}");
    }
}
