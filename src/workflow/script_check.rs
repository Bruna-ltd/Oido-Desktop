//! What the script editor knows about a script without running it: the type of each value as far
//! as it can tell, the problems that shows, and from that the ways to finish what is being typed
//! and the call the caret is in (see `docs/script-builder.md`, ADR-7).
//!
//! Types come from what is written (`"x"`, `[1, 2]`, `#{ a: 1 }`), the inputs, the tools' results
//! and the few helpers a script has, and flow through `let`, fields, loops and branches. What is
//! not known is [`Ty::Any`], which is never a problem: the check only speaks up when it is sure.
//! The bodies of a script's own `fn`s are not typed (Rhai does not hand them out); their calls
//! give `Any`, and the tool calls inside them get the plain check.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use rhai::{ASTNode, Expr, FnCallExpr, Position, Stmt};
use serde_json::{Map, Value, json};

use super::definition::{Field, FieldKind, fields_of_map};
use super::script::{
    ASK, DECIDE, GENERATE, MCP, PARSER, RUN_FLOW, TOOL, WAIT, arg_text, plain_tools, tool_of,
};

/// What a value is, as far as the checker knows.
#[derive(Clone, PartialEq, Debug)]
pub enum Ty {
    Any,
    Unit,
    Bool,
    Int,
    Float,
    Str,
    List(Box<Ty>),
    /// A map with these fields. A closed one has no others, so reading another is a problem; an
    /// open one (a result seen once, a schema that allows more) only offers these.
    Obj(BTreeMap<String, Ty>, bool),
}

/// How many items of a list are looked at to learn its items' type.
const SAMPLE: usize = 20;
/// How deep a learned type goes.
const DEPTH: usize = 6;

impl Ty {
    /// The type of a real value, open everywhere: one value does not show every field there is.
    pub fn of_json(v: &Value) -> Ty {
        Self::of_json_at(v, 0)
    }

    fn of_json_at(v: &Value, depth: usize) -> Ty {
        if depth > DEPTH {
            return Ty::Any;
        }
        match v {
            Value::Null => Ty::Any,
            Value::Bool(_) => Ty::Bool,
            Value::Number(n) if n.is_i64() || n.is_u64() => Ty::Int,
            Value::Number(_) => Ty::Float,
            Value::String(_) => Ty::Str,
            Value::Array(items) => Ty::List(Box::new(
                items
                    .iter()
                    .take(SAMPLE)
                    .map(|i| Self::of_json_at(i, depth + 1))
                    .reduce(Ty::join)
                    .unwrap_or(Ty::Any),
            )),
            Value::Object(m) => Ty::Obj(
                m.iter()
                    .map(|(k, v)| (k.clone(), Self::of_json_at(v, depth + 1)))
                    .collect(),
                false,
            ),
        }
    }

    /// The type a JSON schema describes. An object is closed only when it says so.
    pub fn of_schema(s: &Value) -> Ty {
        match s.get("type").and_then(Value::as_str) {
            Some("string") => Ty::Str,
            Some("integer") => Ty::Int,
            Some("number") => Ty::Float,
            Some("boolean") => Ty::Bool,
            Some("array") => Ty::List(Box::new(s.get("items").map_or(Ty::Any, Ty::of_schema))),
            Some("object") => Ty::Obj(
                s.get("properties")
                    .and_then(Value::as_object)
                    .map(|p| {
                        p.iter()
                            .map(|(k, v)| (k.clone(), Ty::of_schema(v)))
                            .collect()
                    })
                    .unwrap_or_default(),
                s.get("additionalProperties") == Some(&Value::Bool(false)),
            ),
            _ => Ty::Any,
        }
    }

    /// One type for a value that is either: the same, a number for a whole number and a number,
    /// fields from both for two maps (closed only if both are and they agree), else `Any`.
    pub fn join(self, other: Ty) -> Ty {
        match (self, other) {
            (a, b) if a == b => a,
            (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => Ty::Float,
            (Ty::List(a), Ty::List(b)) => Ty::List(Box::new(a.join(*b))),
            (Ty::Obj(mut a, ca), Ty::Obj(b, cb)) => {
                let same_keys = a.keys().eq(b.keys());
                for (k, t) in b {
                    let joined = match a.remove(&k) {
                        Some(old) => old.join(t),
                        None => t,
                    };
                    a.insert(k, joined);
                }
                Ty::Obj(a, ca && cb && same_keys)
            }
            _ => Ty::Any,
        }
    }

    /// The type in words, for the editor.
    pub fn words(&self) -> String {
        match self {
            Ty::Any => "any".into(),
            Ty::Unit => "nothing".into(),
            Ty::Bool => "true/false".into(),
            Ty::Int => "whole number".into(),
            Ty::Float => "number".into(),
            Ty::Str => "text".into(),
            Ty::List(t) => format!("list of {}", t.words()),
            Ty::Obj(f, _) if f.is_empty() => "map".into(),
            Ty::Obj(f, _) => format!(
                "map {{ {} }}",
                f.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        }
    }

    /// Whether a value of this type may be given where a schema asks for `want`. Unknown fits.
    fn fits(&self, want: &str) -> bool {
        match (self, want) {
            (Ty::Any, _) => true,
            (Ty::Str, "string")
            | (Ty::Int, "integer" | "number")
            | (Ty::Float, "number")
            | (Ty::Bool, "boolean")
            | (Ty::List(_), "array")
            | (Ty::Obj(..), "object") => true,
            (_, "string" | "integer" | "number" | "boolean" | "array" | "object") => false,
            _ => true,
        }
    }
}

/// What a tool gives back, when that is fixed: a shell's three fields, text from the others.
pub fn builtin_result(tool: &str) -> Option<Ty> {
    use crate::{files, tools, web};
    if tool == tools::SHELL {
        let fields = [
            ("exit_code", Ty::Int),
            ("stdout", Ty::Str),
            ("stderr", Ty::Str),
        ];
        return Some(Ty::Obj(
            fields.into_iter().map(|(k, t)| (k.to_owned(), t)).collect(),
            true,
        ));
    }
    let clock = match tool {
        super::clock::DATE => Some(&super::clock::DATE_FIELDS[..]),
        super::clock::TIME => Some(&super::clock::TIME_FIELDS[..]),
        _ => None,
    };
    if let Some(fields) = clock {
        return Some(Ty::Obj(
            fields
                .iter()
                .map(|(k, num)| ((*k).to_owned(), if *num { Ty::Int } else { Ty::Str }))
                .collect(),
            true,
        ));
    }
    [
        web::NAME,
        files::READ,
        files::WRITE,
        files::EDIT,
        tools::DELEGATE,
        crate::connector::NAME,
    ]
    .contains(&tool)
    .then_some(Ty::Str)
}

/// The tool a script can call, as the editor offers it.
#[derive(Clone, Debug)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// What the check is told: the tools there are, what each gives back, and the inputs.
pub struct Known<'a> {
    pub tools: &'a [ToolInfo],
    /// What a tool gives back, by its real name: fixed, learned from a run, or `Any`.
    pub result: &'a dyn Fn(&str) -> Ty,
    pub inputs: Ty,
    /// Whether a message starts the workflow, so the script may read `message`.
    pub message: bool,
}

/// What a script started by a message reads as `message` (see `docs/workflow-builder.md`).
pub fn message_ty() -> Ty {
    let s = |n: &str| (n.to_owned(), Ty::Str);
    Ty::Obj(
        [
            s("text"),
            s("file"),
            s("channel"),
            s("chat"),
            s("chat_name"),
            s("sender"),
            s("sender_name"),
            s("id"),
            ("paired".to_owned(), Ty::Bool),
            ("trusted".to_owned(), Ty::Bool),
            ("at".to_owned(), Ty::Int),
        ]
        .into_iter()
        .collect(),
        true,
    )
}

impl Known<'_> {
    fn schema(&self, tool: &str) -> Option<&Value> {
        self.tools
            .iter()
            .find(|t| t.name == tool)
            .map(|t| &t.schema)
    }
}

/// One problem the checker found, where it is (1-based).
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

/// A name a script binds, its type, and the line it is bound on, for finishing names.
#[derive(Clone, PartialEq, Debug)]
pub struct Name {
    pub name: String,
    pub ty: Ty,
    pub line: usize,
}

/// What a check found: its problems, in order, and the names the script binds.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Report {
    pub problems: Vec<Problem>,
    pub names: Vec<Name>,
}

/// Names a script may read without binding them.
const GLOBALS: [&str; 1] = ["inputs"];

/// Every function a script may call that is not its own: Rhai's library and the helpers (from the
/// engine the runner builds on), Rhai's few built into its syntax, and the calls the runner adds.
static FUNCTIONS: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
    let engine = super::expr::base();
    let mut names: BTreeSet<String> = engine
        .gen_fn_signatures(true)
        .iter()
        .filter_map(|sig| sig.split('(').next())
        .map(|n| n.rsplit(' ').next().unwrap_or(n).to_owned())
        .collect();
    let syntax = [
        "print",
        "debug",
        "type_of",
        "Fn",
        "call",
        "curry",
        "is_def_var",
        "is_def_fn",
        "is_shared",
        "eval",
    ];
    let runner = [TOOL, GENERATE, DECIDE, RUN_FLOW, ASK, WAIT, "quoted"];
    names.extend(
        syntax
            .into_iter()
            .chain(runner)
            .chain(plain_tools())
            .map(str::to_owned),
    );
    names
});

/// Checks `src`: what cannot be parsed, unknown names, modules and tools, a tool's argument keys
/// and the types of what is given to it, and fields read from a map whose fields are all known.
pub fn check(src: &str, known: &Known) -> Report {
    let ast = match PARSER.compile(src) {
        Ok(ast) => ast,
        Err(e) => {
            let mut r = Report::default();
            r.problems
                .push(problem(e.position(), e.err_type().to_string()));
            return r;
        }
    };
    let mut w = Walk {
        known,
        scopes: vec![
            GLOBALS
                .iter()
                .map(|g| ((*g).to_owned(), known.inputs.clone()))
                .chain(
                    known
                        .message
                        .then(|| (super::definition::MESSAGE.to_owned(), message_ty())),
                )
                .collect(),
        ],
        report: Report::default(),
        seen: BTreeSet::new(),
        own: ast.iter_functions().map(|f| f.name.to_owned()).collect(),
    };
    for s in ast.statements() {
        w.stmt(s);
    }
    // The calls the walk did not reach (inside the script's own functions) get the plain check.
    let mut rest = Vec::new();
    ast.walk(&mut |path: &[ASTNode]| {
        if let Some(ASTNode::Expr(Expr::FnCall(call, pos))) = path.last()
            && !w.seen.contains(&key(*pos))
        {
            rest.push(((**call).clone(), *pos));
        }
        true
    });
    for (call, pos) in rest {
        let tys: Vec<Ty> = call.args.iter().map(literal).collect();
        w.call_check(&call, pos, &tys);
    }
    let mut r = w.report;
    r.problems.sort_by_key(|p| (p.line, p.column));
    r.problems.dedup();
    r
}

fn key(pos: Position) -> (usize, usize) {
    (pos.line().unwrap_or(0), pos.position().unwrap_or(0))
}

fn problem(pos: Position, message: String) -> Problem {
    Problem {
        line: pos.line().unwrap_or(1),
        column: pos.position().unwrap_or(1),
        message,
    }
}

/// The type of what is written out, without looking at names.
/// The JSON a literal writes out: text, numbers, true/false, lists and maps of them.
fn literal_json(e: &Expr) -> Option<Value> {
    match e {
        Expr::StringConstant(t, _) => Some(Value::String(t.to_string())),
        Expr::IntegerConstant(n, _) => Some(json!(n)),
        Expr::BoolConstant(b, _) => Some(json!(b)),
        Expr::Array(items, _) => items
            .iter()
            .map(literal_json)
            .collect::<Option<_>>()
            .map(Value::Array),
        Expr::Map(m, _) => {
            m.0.iter()
                .map(|(k, v)| Some((k.name.to_string(), literal_json(v)?)))
                .collect::<Option<Map<String, Value>>>()
                .map(Value::Object)
        }
        _ => None,
    }
}

/// The reply fields a call asks for: a `generate`'s third argument, a `delegate`'s `reply`.
/// `None` when it asks for none; an error when they are written wrong.
fn reply_of(call: &FnCallExpr) -> Option<Result<Vec<Field>, String>> {
    let given = if call.name == GENERATE && call.namespace.path.is_empty() {
        call.args.get(2)?
    } else if tool_of(call).as_deref() == Some(crate::tools::DELEGATE) {
        let Some(Expr::Map(map, _)) = call.args.first() else {
            return None;
        };
        &map.0.iter().find(|(k, _)| k.name == "reply")?.1
    } else {
        return None;
    };
    Some(match literal_json(given) {
        Some(Value::Object(m)) => fields_of_map(&m),
        _ => Err(
            "write the reply fields out as a map: #{ score: \"number\", tags: \"list\" }"
                .to_owned(),
        ),
    })
}

/// The type of what a reply of `fields` gives: a map of exactly those.
fn reply_ty(fields: &[Field]) -> Ty {
    let one = |f: &Field| match (f.optional, f.kind) {
        (true, _) => Ty::Any,
        (_, FieldKind::Text | FieldKind::Choice) => Ty::Str,
        (_, FieldKind::Number) => Ty::Float,
        (_, FieldKind::YesNo) => Ty::Bool,
        (_, FieldKind::List) => Ty::List(Box::new(Ty::Str)),
    };
    Ty::Obj(
        fields.iter().map(|f| (f.name.clone(), one(f))).collect(),
        true,
    )
}

fn literal(e: &Expr) -> Ty {
    match e {
        Expr::StringConstant(..) | Expr::InterpolatedString(..) | Expr::CharConstant(..) => Ty::Str,
        Expr::IntegerConstant(..) => Ty::Int,
        Expr::FloatConstant(..) => Ty::Float,
        Expr::BoolConstant(..) => Ty::Bool,
        Expr::Unit(..) => Ty::Unit,
        Expr::Array(items, _) => Ty::List(Box::new(
            items
                .iter()
                .map(literal)
                .reduce(Ty::join)
                .unwrap_or(Ty::Any),
        )),
        Expr::Map(m, _) => Ty::Obj(
            m.0.iter()
                .map(|(k, v)| (k.name.to_string(), literal(v)))
                .collect(),
            true,
        ),
        Expr::DynamicConstant(d, _) => rhai::serde::from_dynamic::<Value>(d)
            .map(|v| Ty::of_json(&v))
            .unwrap_or(Ty::Any),
        _ => Ty::Any,
    }
}

struct Walk<'k, 'a> {
    known: &'k Known<'a>,
    scopes: Vec<BTreeMap<String, Ty>>,
    report: Report,
    /// The calls the walk checked, by where they are.
    seen: BTreeSet<(usize, usize)>,
    /// The script's own functions.
    own: BTreeSet<String>,
}

impl Walk<'_, '_> {
    fn say(&mut self, pos: Position, message: String) {
        self.report.problems.push(problem(pos, message));
    }

    fn lookup(&self, name: &str) -> Option<&Ty> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    fn bind(&mut self, name: &str, ty: Ty, pos: Position) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_owned(), ty.clone());
        }
        self.report.names.push(Name {
            name: name.to_owned(),
            ty,
            line: pos.line().unwrap_or(0),
        });
    }

    fn block(&mut self, stmts: &[Stmt], bound: &[(&str, Ty, Position)]) {
        self.scopes.push(BTreeMap::new());
        for (n, t, p) in bound {
            self.bind(n, t.clone(), *p);
        }
        for s in stmts {
            self.stmt(s);
        }
        self.scopes.pop();
    }

    fn stmt(&mut self, s: &Stmt) {
        match s {
            Stmt::Var(v, _, pos) => {
                let ty = self.expr(&v.1);
                self.bind(&v.0.name, ty, *pos);
            }
            Stmt::Assignment(a) => {
                let ty = self.expr(&a.1.rhs);
                match &a.1.lhs {
                    Expr::Variable(v, _, pos) if v.2.path.is_empty() => {
                        let name = v.1.to_string();
                        match self.lookup(&name).cloned() {
                            None => {
                                self.say(*pos, format!("{name} is not bound: write let {name} = …"))
                            }
                            Some(old) if old != ty => {
                                // A name given another kind of value is whatever it last was.
                                if let Some(scope) =
                                    self.scopes.iter_mut().rev().find(|s| s.contains_key(&name))
                                {
                                    scope.insert(name, old.join(ty));
                                }
                            }
                            Some(_) => {}
                        }
                    }
                    // `m.field = …` or `m["field"] = …` gives a map a field it may not have had.
                    Expr::Dot(bin, ..) | Expr::Index(bin, ..) if matches!(&bin.lhs, Expr::Variable(v, ..) if v.2.path.is_empty()) =>
                    {
                        let Expr::Variable(v, ..) = &bin.lhs else {
                            unreachable!()
                        };
                        let field = match &bin.rhs {
                            Expr::Property(p, _) => Some(p.2.to_string()),
                            Expr::StringConstant(k, _) => Some(k.to_string()),
                            other => {
                                self.expr(other);
                                None
                            }
                        };
                        let name = v.1.to_string();
                        if let Some(scope) =
                            self.scopes.iter_mut().rev().find(|s| s.contains_key(&name))
                            && let Some(Ty::Obj(fields, closed)) = scope.get_mut(&name)
                        {
                            match field {
                                Some(f) => {
                                    fields.insert(f, ty);
                                }
                                None => *closed = false,
                            }
                        }
                    }
                    other => {
                        self.expr(other);
                    }
                }
            }
            Stmt::FnCall(call, pos) => {
                self.call(call, *pos);
            }
            Stmt::Expr(e) => {
                self.expr(e);
            }
            Stmt::Block(b) => self.block(b.statements(), &[]),
            Stmt::If(f, _) => {
                self.expr(&f.expr);
                self.block(f.body.statements(), &[]);
                self.block(f.branch.statements(), &[]);
            }
            Stmt::While(f, _) | Stmt::Do(f, _, _) => {
                self.expr(&f.expr);
                self.block(f.body.statements(), &[]);
            }
            Stmt::For(f, pos) => {
                let over = self.expr(&f.2.expr);
                let item = match over {
                    Ty::List(t) => *t,
                    Ty::Str => Ty::Str,
                    _ => Ty::Any,
                };
                let mut bound = vec![(f.0.name.as_str(), item, *pos)];
                if let Some(counter) = &f.1 {
                    bound.push((counter.name.as_str(), Ty::Int, *pos));
                }
                self.block(f.2.body.statements(), &bound);
            }
            Stmt::TryCatch(f, pos) => {
                self.block(f.body.statements(), &[]);
                match &f.expr {
                    Expr::Variable(v, ..) => {
                        let name = v.1.to_string();
                        self.block(f.branch.statements(), &[(name.as_str(), Ty::Any, *pos)]);
                    }
                    _ => self.block(f.branch.statements(), &[]),
                }
            }
            Stmt::Return(Some(e), ..) | Stmt::BreakLoop(Some(e), ..) => {
                self.expr(e);
            }
            Stmt::Import(_, pos) => self.say(*pos, "a script cannot import".to_owned()),
            // A switch's cases are not walked: what they bind stays in them, and their calls get the
            // plain check.
            Stmt::Switch(sw, _) => {
                self.expr(&sw.0);
            }
            _ => {}
        }
    }

    fn expr(&mut self, e: &Expr) -> Ty {
        match e {
            Expr::Variable(v, _, pos) => {
                if !v.2.path.is_empty() {
                    return Ty::Any;
                }
                let name = v.1.as_str();
                match self.lookup(name) {
                    Some(t) => t.clone(),
                    None => {
                        self.say(*pos, format!("{name} is not bound here"));
                        Ty::Any
                    }
                }
            }
            Expr::InterpolatedString(parts, _) => {
                for p in parts {
                    self.expr(p);
                }
                Ty::Str
            }
            Expr::Array(items, _) => Ty::List(Box::new(
                items
                    .iter()
                    .map(|i| self.expr(i))
                    .reduce(Ty::join)
                    .unwrap_or(Ty::Any),
            )),
            Expr::Map(m, _) => Ty::Obj(
                m.0.iter()
                    .map(|(k, v)| (k.name.to_string(), self.expr(v)))
                    .collect(),
                true,
            ),
            Expr::FnCall(call, pos) => self.call(call, *pos),
            Expr::Dot(bin, _, _) => {
                let base = self.expr(&bin.lhs);
                self.chain(base, &bin.rhs)
            }
            Expr::Index(bin, _, _) => {
                let base = self.expr(&bin.lhs);
                self.index(base, &bin.rhs)
            }
            Expr::And(xs, _) | Expr::Or(xs, _) => {
                for x in xs.iter() {
                    self.expr(x);
                }
                Ty::Bool
            }
            Expr::Coalesce(xs, _) => xs
                .iter()
                .map(|x| self.expr(x))
                .reduce(Ty::join)
                .unwrap_or(Ty::Any),
            Expr::Stmt(b) => {
                self.block(b.statements(), &[]);
                Ty::Any
            }
            other => literal(other),
        }
    }

    /// What `rhs` reads from a value of type `base`: `.field`, `.method(..)`, `[i]`, chained.
    fn chain(&mut self, base: Ty, rhs: &Expr) -> Ty {
        match rhs {
            Expr::Property(p, pos) => self.field(&base, &p.2, *pos),
            Expr::MethodCall(call, pos) => {
                for a in call.args.iter() {
                    self.expr(a);
                }
                self.seen.insert(key(*pos));
                if !self.exists(&call.name) {
                    self.say(*pos, format!("there is no method .{}()", call.name));
                }
                method(&base, &call.name)
            }
            Expr::Dot(bin, _, _) => {
                let mid = self.chain(base, &bin.lhs);
                self.chain(mid, &bin.rhs)
            }
            Expr::Index(bin, _, _) => {
                let mid = self.chain(base, &bin.lhs);
                self.index(mid, &bin.rhs)
            }
            other => {
                self.expr(other);
                Ty::Any
            }
        }
    }

    fn index(&mut self, base: Ty, at: &Expr) -> Ty {
        self.expr(at);
        match (base, at) {
            (Ty::List(t), _) => *t,
            (Ty::Str, _) => Ty::Str,
            (Ty::Obj(f, _), Expr::StringConstant(k, _)) => {
                f.get(k.as_str()).cloned().unwrap_or(Ty::Any)
            }
            _ => Ty::Any,
        }
    }

    fn field(&mut self, base: &Ty, name: &str, pos: Position) -> Ty {
        match base {
            Ty::Obj(f, closed) => match f.get(name) {
                Some(t) => t.clone(),
                None if *closed => {
                    let has = f.keys().cloned().collect::<Vec<_>>().join(", ");
                    self.say(
                        pos,
                        format!("there is no field {name} here; there are: {has}"),
                    );
                    Ty::Any
                }
                None => Ty::Any,
            },
            Ty::Str | Ty::List(_) if name == "len" => Ty::Int,
            Ty::Any => Ty::Any,
            other => {
                self.say(pos, format!("{} has no field {name}", other.words()));
                Ty::Any
            }
        }
    }

    fn call(&mut self, call: &FnCallExpr, pos: Position) -> Ty {
        self.seen.insert(key(pos));
        let tys: Vec<Ty> = call.args.iter().map(|a| self.expr(a)).collect();
        if call.op_token.is_some() || is_operator(&call.name) {
            return operator(&call.name, &tys);
        }
        self.call_check(call, pos, &tys);
        let path: Vec<&str> = call
            .namespace
            .path
            .iter()
            .map(|i| i.name.as_str())
            .collect();
        if let Some(Ok(fields)) = reply_of(call) {
            return reply_ty(&fields);
        }
        if let Some(tool) = tool_of(call) {
            return (self.known.result)(&tool);
        }
        if !path.is_empty() {
            return Ty::Any;
        }
        match call.name.as_str() {
            TOOL => match call.args.first() {
                Some(Expr::StringConstant(t, _)) => (self.known.result)(t),
                _ => Ty::Any,
            },
            GENERATE | DECIDE | "quoted" | "to_json" | "trimmed" | "type_of" | "to_string" => {
                Ty::Str
            }
            "lines" | "split" => Ty::List(Box::new(Ty::Str)),
            "len" => Ty::Int,
            ASK | "matches" | "contains" | "is_empty" => Ty::Bool,
            WAIT => Ty::Obj([("waited".to_owned(), Ty::Int)].into_iter().collect(), true),
            "range" => Ty::List(Box::new(Ty::Int)),
            _ => Ty::Any,
        }
    }

    /// Whether a script can call a function or method of this name.
    fn exists(&self, name: &str) -> bool {
        FUNCTIONS.contains(name)
            || self.own.contains(name)
            || self.known.tools.iter().any(|t| t.name == name)
    }

    /// A call's module, tool and argument checks, given the types of its arguments.
    fn call_check(&mut self, call: &FnCallExpr, pos: Position, tys: &[Ty]) {
        if let Some(Err(why)) = reply_of(call) {
            self.say(pos, why);
        }
        let path: Vec<&str> = call
            .namespace
            .path
            .iter()
            .map(|i| i.name.as_str())
            .collect();
        match path.as_slice() {
            [] | [MCP, _] => {}
            [MCP] => {
                return self.say(
                    pos,
                    format!("write an MCP tool as mcp::server::{}", call.name),
                );
            }
            _ => return self.say(pos, format!("there is no module {}", path.join("::"))),
        }
        if path.is_empty() && matches!(call.name.as_str(), TOOL | RUN_FLOW) {
            let Some(Expr::StringConstant(name, _)) = call.args.first() else {
                return self.say(
                    pos,
                    format!(
                        "write the name {} takes out in quotes, so the run can have it ready",
                        call.name
                    ),
                );
            };
            if call.name == TOOL && self.known.schema(name).is_none() {
                self.say(pos, format!("there is no tool {name}"));
            }
            return;
        }
        let Some(tool) = tool_of(call) else {
            if path.is_empty() && !self.exists(&call.name) {
                self.say(
                    pos,
                    format!(
                        "there is no function {}; to pull things out of text use split, lines, contains, matches, or generate",
                        call.name
                    ),
                );
            }
            return;
        };
        let Some(schema) = self.known.schema(&tool).cloned() else {
            return self.say(pos, format!("there is no tool {tool}"));
        };
        if tool == crate::tools::DELEGATE && arg_text(call, "agent").is_none() {
            self.say(pos, "write the team member's name out in quotes: delegate(#{ agent: \"Name\", task: .. })".to_owned());
        }
        let Some(first) = call.args.first() else {
            return self.say(
                pos,
                format!("{tool} takes a map of arguments: {}(#{{ .. }})", call.name),
            );
        };
        if call.args.len() > 1 {
            self.say(pos, format!("{tool} takes one map of arguments"));
        }
        let Expr::Map(map, map_pos) = first else {
            if let Some(t) = tys.first().filter(|t| !matches!(t, Ty::Any | Ty::Obj(..))) {
                self.say(
                    pos,
                    format!("{tool} takes a map of arguments, not {}", t.words()),
                );
            }
            return;
        };
        let props = schema.get("properties").and_then(Value::as_object);
        let given_tys = match tys.first() {
            Some(Ty::Obj(f, _)) => f.clone(),
            _ => BTreeMap::new(),
        };
        for (k, value) in map.0.iter() {
            // A schema that names no arguments says nothing about them.
            let Some(props) = props else { break };
            if tool == crate::tools::DELEGATE && k.name == "reply" {
                continue;
            }
            let Some(prop) = props.get(k.name.as_str()) else {
                let takes = props.keys().cloned().collect::<Vec<_>>().join(", ");
                self.say(
                    k.pos,
                    format!(
                        "{tool} has no argument {:?}; it takes: {takes}",
                        k.name.as_str()
                    ),
                );
                continue;
            };
            let got = given_tys.get(k.name.as_str()).cloned().unwrap_or(Ty::Any);
            if let Some(want) = prop.get("type").and_then(Value::as_str)
                && !got.fits(want)
            {
                self.say(
                    value.position(),
                    format!("{} is {}, not {}", k.name, plain(want), got.words()),
                );
            }
        }
        let given: BTreeSet<&str> = map.0.iter().map(|(k, _)| k.name.as_str()).collect();
        let required = schema.get("required").and_then(Value::as_array);
        for r in required.into_iter().flatten().filter_map(Value::as_str) {
            if !given.contains(r) {
                self.say(*map_pos, format!("{tool} needs {r:?}"));
            }
        }
    }
}

/// A JSON schema type in words.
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

fn is_operator(name: &str) -> bool {
    name.chars().all(|c| !c.is_alphanumeric() && c != '_')
}

fn operator(op: &str, tys: &[Ty]) -> Ty {
    match op {
        "==" | "!=" | "<" | ">" | "<=" | ">=" | "!" | "in" => Ty::Bool,
        ".." | "..=" => Ty::List(Box::new(Ty::Int)),
        "+" if tys.contains(&Ty::Str) => Ty::Str,
        "+" if tys.iter().any(|t| matches!(t, Ty::List(_))) => tys[0].clone(),
        "+" | "-" | "*" | "/" | "%" | "**" => match tys {
            [Ty::Int, Ty::Int] | [Ty::Int] => Ty::Int,
            [a, b] if matches!(a, Ty::Int | Ty::Float) && matches!(b, Ty::Int | Ty::Float) => {
                Ty::Float
            }
            [Ty::Float] => Ty::Float,
            _ => Ty::Any,
        },
        _ => Ty::Any,
    }
}

/// What calling `name` on a value of type `base` gives, for the methods scripts use most.
fn method(base: &Ty, name: &str) -> Ty {
    match (base, name) {
        (_, "len" | "index_of") => Ty::Int,
        (_, "contains" | "starts_with" | "ends_with" | "is_empty" | "matches" | "some" | "all") => {
            Ty::Bool
        }
        (
            _,
            "trimmed" | "to_upper" | "to_lower" | "sub_string" | "to_string" | "to_json"
            | "replace",
        ) => Ty::Str,
        (_, "lines" | "split") => Ty::List(Box::new(Ty::Str)),
        (Ty::Obj(..), "keys") => Ty::List(Box::new(Ty::Str)),
        (Ty::List(_), "filter" | "retain" | "sort" | "reverse" | "extract" | "drain") => {
            base.clone()
        }
        (Ty::List(t), "get" | "pop" | "shift" | "remove") => (**t).clone(),
        (Ty::List(_), "map") => Ty::List(Box::new(Ty::Any)),
        (_, "push" | "insert" | "clear" | "append") => Ty::Unit,
        _ => Ty::Any,
    }
}

/// The methods offered after a dot, by the type of the value.
fn methods_of(base: &Ty) -> &'static [&'static str] {
    match base {
        Ty::Str => &[
            "len()",
            "trimmed()",
            "lines()",
            "split(",
            "contains(",
            "starts_with(",
            "ends_with(",
            "to_upper()",
            "to_lower()",
            "replace(",
            "sub_string(",
            "is_empty()",
            "matches(",
        ],
        Ty::List(_) => &[
            "len()",
            "map(|x| ",
            "filter(|x| ",
            "reduce(|a, b| ",
            "contains(",
            "push(",
            "sort()",
            "reverse()",
            "get(",
            "index_of(",
            "is_empty()",
            "some(|x| ",
            "all(|x| ",
        ],
        Ty::Obj(..) => &["keys()", "values()", "contains(", "len()", "to_json()"],
        _ => &[],
    }
}

// ---- finishing what is typed, and the call the caret is in

/// One way to finish what is typed: what the list shows, what goes in, and a word on it.
#[derive(Clone, PartialEq, Debug)]
pub struct Suggestion {
    pub label: String,
    pub insert: String,
    pub detail: String,
}

/// Ways to finish the word that starts at `from` and ends at the caret.
#[derive(Clone, PartialEq, Debug)]
pub struct Completions {
    pub from: usize,
    pub items: Vec<Suggestion>,
}

/// How many ways to finish are offered.
const OFFERED: usize = 10;

const KEYWORDS: [&str; 12] = [
    "let", "if", "else", "for", "in", "while", "loop", "fn", "return", "try", "catch", "break",
];

fn ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The word being typed just before `caret`, and where it starts.
fn word_before(src: &str, caret: usize) -> (usize, &str) {
    let head = &src[..caret];
    let from = head
        .char_indices()
        .rev()
        .find(|(_, c)| !ident_char(*c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    (from, &head[from..])
}

/// The MCP servers among the tools, by the name a script writes them with.
fn servers(tools: &[ToolInfo]) -> BTreeSet<String> {
    tools
        .iter()
        .filter_map(|t| t.name.strip_prefix(crate::mcp::PREFIX))
        .filter_map(|rest| rest.split_once("__").map(|(s, _)| s.to_owned()))
        .collect()
}

/// The real tool a callee written before `(` names: `shell`, `mcp::gh::list`.
fn tool_named(callee: &str) -> Option<String> {
    match callee.split("::").collect::<Vec<_>>().as_slice() {
        [name] => plain_tools().find(|t| t == name).map(str::to_owned),
        [MCP, server, tool] => Some(format!("{}{server}__{tool}", crate::mcp::PREFIX)),
        _ => None,
    }
}

/// The callee written just before byte `at` (where `(` is): letters, digits, `_` and `::`.
fn callee_before(src: &str, at: usize) -> &str {
    let head = src[..at].trim_end();
    let from = head
        .char_indices()
        .rev()
        .find(|(_, c)| !(ident_char(*c) || *c == ':'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    &head[from..]
}

/// Where the innermost bracket of `kind` still open at `caret` is. Strings and comments are not
/// told apart from code, which a stray bracket in one can fool.
fn open_bracket(src: &str, caret: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in src[..caret].char_indices().rev() {
        if c == close {
            depth += 1;
        } else if c == open {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
    }
    None
}

/// The tool whose argument map the caret is in, at the place of a key: its real name and the
/// keys already written.
fn arg_key_place(src: &str, caret: usize, word_from: usize) -> Option<(String, Vec<String>)> {
    let brace = open_bracket(src, caret, '{', '}')?;
    if !src[..brace].ends_with('#') {
        return None;
    }
    let paren = src[..brace - 1].trim_end();
    if !paren.ends_with('(') {
        return None;
    }
    let tool = tool_named(callee_before(src, paren.len() - 1))?;
    let inside = &src[brace + 1..word_from];
    // A key goes after `{` or a `,` at the map's own depth, with nothing but spaces before it.
    let mut depth = 0i32;
    let mut last_sep = 0;
    for (i, c) in inside.char_indices() {
        match c {
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => depth -= 1,
            ',' if depth == 0 => last_sep = i + 1,
            _ => {}
        }
    }
    if depth != 0 || !inside[last_sep..].trim().is_empty() {
        return None;
    }
    let written = inside
        .split(',')
        .filter_map(|part| part.split_once(':').map(|(k, _)| k.trim().to_owned()))
        .collect();
    Some((tool, written))
}

/// The ways to finish what is typed at `caret`, from what the check found and the tools there
/// are. `None` when there is nothing to offer.
pub fn complete(
    src: &str,
    caret: usize,
    report: &Report,
    tools: &[ToolInfo],
) -> Option<Completions> {
    if caret > src.len() || !src.is_char_boundary(caret) {
        return None;
    }
    if in_text(src, caret) {
        return None;
    }
    let (from, word) = word_before(src, caret);
    let before = &src[..from];
    let lower = word.to_lowercase();
    let wanted = |label: &str| label.to_lowercase().starts_with(&lower) && label != word;
    let mut items: Vec<Suggestion> = Vec::new();
    if before.ends_with("::") {
        let callee = callee_before(before, before.len());
        if callee == format!("{MCP}::") {
            for s in servers(tools) {
                if wanted(&s) {
                    items.push(Suggestion {
                        insert: format!("{s}::"),
                        label: s,
                        detail: "MCP server".into(),
                    });
                }
            }
        } else if let Some(server) = callee
            .strip_prefix(&format!("{MCP}::"))
            .and_then(|r| r.strip_suffix("::"))
        {
            let prefix = format!("{}{server}__", crate::mcp::PREFIX);
            for t in tools.iter().filter(|t| t.name.starts_with(&prefix)) {
                let name = &t.name[prefix.len()..];
                if name.chars().all(ident_char) && wanted(name) {
                    items.push(Suggestion {
                        label: name.to_owned(),
                        insert: format!("{name}(#{{ "),
                        detail: first_line(&t.description),
                    });
                }
            }
        }
    } else if before.ends_with('.') {
        let chain = callee_before_dot(before);
        let ty = type_of_chain(chain, report, line_of(src, caret));
        if let Ty::Obj(fields, _) = &ty {
            for (k, t) in fields {
                if wanted(k) {
                    items.push(Suggestion {
                        label: k.clone(),
                        insert: k.clone(),
                        detail: t.words(),
                    });
                }
            }
        }
        for m in methods_of(&ty) {
            let name = m.trim_end_matches(|c: char| !ident_char(c));
            if wanted(name) {
                items.push(Suggestion {
                    label: name.to_owned(),
                    insert: (*m).to_owned(),
                    detail: "method".into(),
                });
            }
        }
    } else if let Some((tool, written)) = arg_key_place(src, caret, from) {
        let schema = tools
            .iter()
            .find(|t| t.name == tool)
            .map(|t| t.schema.clone())
            .unwrap_or(Value::Null);
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (k, p) in props {
                if written.contains(k) || !wanted(k) {
                    continue;
                }
                let mut detail = Ty::of_schema(p).words();
                if required.contains(&k.as_str()) {
                    detail.push_str(", needed");
                }
                items.push(Suggestion {
                    label: k.clone(),
                    insert: format!("{k}: "),
                    detail,
                });
            }
        }
        // What is needed first.
        items.sort_by_key(|s| !s.detail.ends_with("needed"));
    } else if !word.is_empty() {
        let line = line_of(src, caret);
        let mut names: BTreeMap<&str, &Ty> = BTreeMap::new();
        for n in report.names.iter().filter(|n| n.line <= line) {
            names.insert(&n.name, &n.ty);
        }
        for (n, t) in names {
            if wanted(n) {
                items.push(Suggestion {
                    label: n.to_owned(),
                    insert: n.to_owned(),
                    detail: t.words(),
                });
            }
        }
        if wanted("inputs") {
            items.push(Suggestion {
                label: "inputs".into(),
                insert: "inputs".into(),
                detail: "what the run was given".into(),
            });
        }
        for t in tools.iter().filter(|t| !crate::mcp::is_tool(&t.name)) {
            if wanted(&t.name) {
                items.push(Suggestion {
                    label: t.name.clone(),
                    insert: format!("{}(#{{ ", t.name),
                    detail: first_line(&t.description),
                });
            }
        }
        if wanted(MCP) && !servers(tools).is_empty() {
            items.push(Suggestion {
                label: MCP.into(),
                insert: format!("{MCP}::"),
                detail: "MCP tools".into(),
            });
        }
        for (name, insert, detail) in [
            (GENERATE, "generate(\"", "the model writes text"),
            (DECIDE, "decide(\"", "the model picks one of fixed options"),
            (RUN_FLOW, "run_flow(\"", "runs another workflow"),
            (TOOL, "tool(\"", "a tool by its exact name"),
            (ASK, "ask(\"", "waits for you to approve"),
            (WAIT, "wait(", "waits seconds; a long wait pauses the run"),
        ] {
            if wanted(name) {
                items.push(Suggestion {
                    label: name.into(),
                    insert: insert.into(),
                    detail: detail.into(),
                });
            }
        }
        for k in KEYWORDS {
            if wanted(k) && word.len() >= 2 {
                items.push(Suggestion {
                    label: k.into(),
                    insert: format!("{k} "),
                    detail: "keyword".into(),
                });
            }
        }
    }
    items.truncate(OFFERED);
    (!items.is_empty()).then_some(Completions { from, items })
}

/// Whether `caret` is inside a string or a comment on its line, where nothing is offered.
fn in_text(src: &str, caret: usize) -> bool {
    let line = &src[src[..caret].rfind('\n').map_or(0, |i| i + 1)..caret];
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut prev = ' ';
    for ch in line.chars() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if ch == '\\' => escaped = true,
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '`' => quote = Some(ch),
            None if ch == '/' && prev == '/' => return true,
            None => {}
        }
        prev = ch;
    }
    quote.is_some()
}

fn first_line(text: &str) -> String {
    crate::runs::clip(text.lines().next().unwrap_or_default(), 80).0
}

fn line_of(src: &str, at: usize) -> usize {
    src[..at].matches('\n').count() + 1
}

/// `a.b.c` written just before a final `.`.
fn callee_before_dot(before: &str) -> &str {
    let head = &before[..before.len() - 1];
    let from = head
        .char_indices()
        .rev()
        .find(|(_, c)| !(ident_char(*c) || *c == '.'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    &head[from..]
}

/// The type of `a.b.c`, from the last binding of `a` on or before `line`.
fn type_of_chain(chain: &str, report: &Report, line: usize) -> Ty {
    let mut parts = chain.split('.');
    let Some(first) = parts.next() else {
        return Ty::Any;
    };
    let mut ty = report
        .names
        .iter()
        .rev()
        .find(|n| n.name == first && n.line <= line)
        .map(|n| n.ty.clone())
        .unwrap_or(Ty::Any);
    for p in parts {
        ty = match ty {
            Ty::Obj(f, _) => f.get(p).cloned().unwrap_or(Ty::Any),
            _ => Ty::Any,
        };
    }
    ty
}

/// One argument of the call the caret is in.
#[derive(Clone, PartialEq, Debug)]
pub struct Param {
    pub name: String,
    pub ty: String,
    pub required: bool,
    pub description: String,
}

/// The call the caret is in, to show what it takes.
#[derive(Clone, PartialEq, Debug)]
pub struct Signature {
    pub call: String,
    pub description: String,
    pub params: Vec<Param>,
    /// What it gives back, in words.
    pub gives: String,
}

/// The call the caret is inside the brackets of, if it is a tool or one of the script's helpers.
pub fn signature(
    src: &str,
    caret: usize,
    tools: &[ToolInfo],
    result: &dyn Fn(&str) -> Ty,
) -> Option<Signature> {
    if caret > src.len() || !src.is_char_boundary(caret) {
        return None;
    }
    let paren = open_bracket(src, caret, '(', ')')?;
    let callee = callee_before(src, paren);
    let helper =
        |call: &str, description: &str, params: &[(&str, &str, bool)], gives: &str| Signature {
            call: call.to_owned(),
            description: description.to_owned(),
            params: params
                .iter()
                .map(|(n, t, r)| Param {
                    name: (*n).into(),
                    ty: (*t).into(),
                    required: *r,
                    description: String::new(),
                })
                .collect(),
            gives: gives.to_owned(),
        };
    match callee {
        GENERATE => {
            return Some(helper(
                "generate(instruction, data?, reply?)",
                "The model writes one piece of text. Data is kept apart from the instruction. With a reply map (#{ score: \"number\", level: [\"low\", \"high\"], why: \"text?\" }) it answers with exactly those fields, checked.",
                &[
                    ("instruction", "text", true),
                    ("data", "any", false),
                    ("reply", "map", false),
                ],
                "text, or a map of the reply fields",
            ));
        }
        DECIDE => {
            return Some(helper(
                "decide(question, options, input)",
                "The model picks exactly one of the options about the input.",
                &[
                    ("question", "text", true),
                    ("options", "list of text", true),
                    ("input", "any", true),
                ],
                "text: one of the options",
            ));
        }
        RUN_FLOW => {
            return Some(helper(
                "run_flow(name, inputs?)",
                "Runs another workflow the agent may run, and gives its result.",
                &[("name", "text", true), ("inputs", "map", false)],
                "any",
            ));
        }
        ASK => {
            return Some(helper(
                "ask(question)",
                "Waits for you to approve. Declining throws an error a catch can handle. The run keeps waiting across a restart.",
                &[("question", "text", true)],
                "true",
            ));
        }
        WAIT => {
            return Some(helper(
                "wait(seconds)",
                "Waits. Up to two minutes it waits here; longer, the run pauses and goes on later, even after a restart.",
                &[("seconds", "whole number", true)],
                "map { waited }",
            ));
        }
        TOOL => {
            return Some(helper(
                "tool(name, args)",
                "Calls a tool by its exact name.",
                &[("name", "text", true), ("args", "map", true)],
                "any",
            ));
        }
        _ => {}
    }
    let tool = tool_named(callee)?;
    let info = tools.iter().find(|t| t.name == tool)?;
    let required: Vec<&str> = info
        .schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let params = info
        .schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| {
            p.iter()
                .map(|(k, v)| Param {
                    name: k.clone(),
                    ty: Ty::of_schema(v).words(),
                    required: required.contains(&k.as_str()),
                    description: v
                        .get("description")
                        .and_then(Value::as_str)
                        .map(first_line)
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Signature {
        call: format!("{callee}(#{{ .. }})"),
        description: first_line(&info.description),
        params,
        gives: result(&tool).words(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tools() -> Vec<ToolInfo> {
        vec![
            ToolInfo {
                name: "shell".into(),
                description: "Run a command".into(),
                schema: json!({
                    "properties": {"command": {"type": "string", "description": "What to run"}, "timeout": {"type": "number"}},
                    "required": ["command"]
                }),
            },
            ToolInfo {
                name: "mcp__gh__list_issues".into(),
                description: "List issues".into(),
                schema: json!({"properties": {"repo": {"type": "string"}}, "required": ["repo"]}),
            },
        ]
    }

    fn result(tool: &str) -> Ty {
        builtin_result(tool).unwrap_or(Ty::Any)
    }

    fn report(src: &str) -> Report {
        let tools = tools();
        let known = Known {
            tools: &tools,
            result: &result,
            inputs: Ty::Obj([("who".to_owned(), Ty::Str)].into_iter().collect(), true),
            message: false,
        };
        check(src, &known)
    }

    fn messages(src: &str) -> Vec<String> {
        report(src)
            .problems
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn tool_calls_are_checked_against_their_schemas() {
        let src = "shell(#{ comand: \"ls\" });\nshell(#{ command: 1, timeout: 2 });\nmcp::gh::nope(#{});\nfoo::bar();\nlet ok = shell(#{ command: \"x\" });";
        let found = messages(src);
        assert_eq!(found.len(), 5, "{found:#?}");
        assert_eq!(found[0], "line 1: shell needs \"command\"");
        assert!(found[1].starts_with("line 1: shell has no argument \"comand\""));
        assert_eq!(found[2], "line 2: command is text, not whole number");
        assert_eq!(found[3], "line 3: there is no tool mcp__gh__nope");
        assert_eq!(found[4], "line 4: there is no module foo");
        assert_eq!(report("let x = ;").problems[0].line, 1);
        assert_eq!(
            messages("let w = \"x\"; run_flow(w); tool(\"gone\", #{})").len(),
            2
        );
    }

    #[test]
    fn a_reply_map_types_the_answer_and_is_checked_where_it_is_written() {
        let src = "let r = generate(\"rate\", (), #{ score: \"number\", p: [\"a\", \"b\"] });\nlet x = r.scroe;\nlet a = delegate(#{ agent: \"Ann\", task: \"t\", reply: #{ total: \"number\" } });\nlet y = a.totl;\ngenerate(\"x\", (), #{ s: \"date\" });";
        // The test's tools have no delegate; what matters is that `reply` is not called unknown.
        let found: Vec<String> = messages(src)
            .into_iter()
            .filter(|m| !m.contains("no tool delegate"))
            .collect();
        assert_eq!(found.len(), 3, "{found:#?}");
        assert!(
            found[0].starts_with("line 2: there is no field scroe here; there are: p, score"),
            "{}",
            found[0]
        );
        assert!(
            found[1].starts_with("line 4: there is no field totl here; there are: total"),
            "{}",
            found[1]
        );
        assert!(
            found[2].starts_with("line 5: the field s is \"date\""),
            "{}",
            found[2]
        );
    }

    #[test]
    fn types_flow_through_names_and_show_wrong_fields_and_arguments() {
        let src = "let r = shell(#{ command: \"ls\" });\nlet n = r.exit_code;\nlet bad = r.stdot;\nshell(#{ command: n });\nlet who = inputs.who;\nshell(#{ command: `say ${who}` });";
        let found = messages(src);
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(found[0].starts_with(
            "line 3: there is no field stdot here; there are: exit_code, stderr, stdout"
        ));
        assert_eq!(found[1], "line 4: command is text, not whole number");
        let r = report(src);
        let n = r.names.iter().find(|n| n.name == "n").unwrap();
        assert_eq!(n.ty, Ty::Int);
    }

    #[test]
    fn unknown_names_are_problems_but_loop_catch_and_unknown_values_are_not() {
        let src = "for f in shell(#{command: \"ls\"}).stdout.lines() { f.len(); }\ntry { x } catch (e) { e.anything }\nlet m = mcp::gh::list_issues(#{ repo: \"a\" });\nm.whatever.deep;\ny = 1;";
        let found = messages(src);
        assert_eq!(found.len(), 2, "{found:#?}");
        assert_eq!(found[0], "line 2: x is not bound here");
        assert!(found[1].starts_with("line 5: y is not bound"));
    }

    #[test]
    fn a_function_or_method_that_does_not_exist_is_a_problem_before_it_runs() {
        let src = "fn tidy(t) { t.trimmed() }\nlet page = shell(#{ command: \"ls\" }).stdout;\nlet heads = regex_extract(page, \"h2\", 5);\nlet n = page.length();\nlet ok = tidy(page).lines().filter(|l| l.contains(\"x\")).len() + parse_json(\"1\") + page.len();\nprint(type_of(ok));\nquoted(page)";
        let found = messages(src);
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(
            found[0].starts_with("line 3: there is no function regex_extract"),
            "{}",
            found[0]
        );
        assert_eq!(found[1], "line 4: there is no method .length()");
    }

    #[test]
    fn a_learned_result_is_open_and_a_schema_closes_only_when_it_says_so() {
        let learned = Ty::of_json(&json!([{"title": "a", "n": 1}, {"title": "b", "n": 2.5}]));
        let Ty::List(item) = &learned else { panic!() };
        assert_eq!(
            **item,
            Ty::Obj(
                [("n".into(), Ty::Float), ("title".into(), Ty::Str)]
                    .into_iter()
                    .collect(),
                false
            )
        );
        let closed = Ty::of_schema(
            &json!({"type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": false}),
        );
        assert!(matches!(closed, Ty::Obj(_, true)));
        assert!(matches!(
            Ty::of_schema(&json!({"type": "object"})),
            Ty::Obj(_, false)
        ));
    }

    fn labels(src: &str) -> Vec<String> {
        let caret = src.find('|').unwrap();
        let text = src.replacen('|', "", 1);
        let r = report(&text);
        complete(&text, caret, &r, &tools())
            .map(|c| c.items.into_iter().map(|i| i.label).collect())
            .unwrap_or_default()
    }

    #[test]
    fn what_is_offered_fits_where_the_caret_is() {
        assert_eq!(labels("sh|"), ["shell"]);
        assert_eq!(
            labels("let r = shell(#{ command: \"ls\" });\nr.s|"),
            ["stderr", "stdout"]
        );
        assert_eq!(
            labels("let r = shell(#{ command: \"ls\" });\nr.stdout.tr|"),
            ["trimmed"]
        );
        assert_eq!(labels("shell(#{ |"), ["command", "timeout"]);
        assert_eq!(labels("shell(#{ command: \"x\", |"), ["timeout"]);
        assert_eq!(labels("mcp::|"), ["gh"]);
        assert_eq!(labels("mcp::gh::l|"), ["list_issues"]);
        assert_eq!(labels("let files = 1;\nfi|"), ["files"]);
        assert!(labels("shell(#{ command: \"a|").is_empty());
        assert!(labels("// a note: sh|").is_empty());
        assert_eq!(labels("let s = \"x\"; sh|"), ["shell"]);
    }

    #[test]
    fn the_call_the_caret_is_in_says_what_it_takes_and_gives() {
        let src = "let r = shell(#{ command: \"ls\", ";
        let sig = signature(src, src.len(), &tools(), &result).unwrap();
        assert_eq!(sig.call, "shell(#{ .. })");
        assert_eq!(sig.gives, "map { exit_code, stderr, stdout }");
        assert!(
            sig.params
                .iter()
                .any(|p| p.name == "command" && p.required && p.ty == "text")
        );
        let sig = signature("decide(\"ok?\", ", 14, &tools(), &result).unwrap();
        assert!(sig.call.starts_with("decide"));
        assert!(signature("let x = 1", 9, &tools(), &result).is_none());
    }

    #[test]
    fn a_keystroke_stays_cheap_with_many_tools_and_a_long_script() {
        let mut many = tools();
        for i in 0..500 {
            many.push(ToolInfo {
                name: format!("mcp__srv{}__tool_{i}", i % 20),
                description: "A tool".into(),
                schema: json!({"properties": {"q": {"type": "string"}}, "required": ["q"]}),
            });
        }
        let line = "let r = shell(#{ command: \"ls\" }); let n = r.stdout.lines(); for f in n { f.len(); }\n";
        let src = format!("{}let x = r.st", line.repeat(60));
        let known = Known {
            tools: &many,
            result: &result,
            inputs: Ty::Obj(BTreeMap::new(), true),
            message: false,
        };
        let began = std::time::Instant::now();
        for _ in 0..10 {
            let r = check(&src, &known);
            let _ = complete(&src, src.len(), &r, &many);
            let _ = signature(&src, src.len(), &many, &result);
        }
        // Ten keystrokes' work: generous, so only a blow-up fails it.
        assert!(
            began.elapsed() < std::time::Duration::from_millis(500),
            "{:?}",
            began.elapsed()
        );
    }

    #[test]
    fn a_field_given_to_a_map_later_can_be_read() {
        assert!(messages("let m = #{};\nm[\"a\"] = 1;\nm.b = \"x\";\nm.a + m.b.len()").is_empty());
        assert_eq!(messages("let m = #{};\nm.a = 1;\nm.c").len(), 1);
    }
}
