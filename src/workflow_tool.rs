//! The `workflows` tool: an agent lists, reads, makes, changes and deletes its saved workflows.
//! `list` and `get` answer at once. `create`, `update` and `delete` wait for the person on an
//! approval card ([`check`]), and what they approve is published as it is, like a workflow saved
//! from a chat.

use serde_json::{Value, json};

use crate::app::{App, now};
use crate::completion::ToolSpec;
use crate::guard::Action;
use crate::guard::actions::Finding;
use crate::model::Message;
use crate::workflow::Saved;
use crate::workflow::definition::{Definition, Trigger, plain, validate};

pub const NAME: &str = "workflows";
/// The rule an approval card for a change names.
pub const RULE: &str = "workflow.change";
/// Most of a workflow `get` gives back.
const MOST: usize = 16_000;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: NAME.into(),
        description: "Manage your saved workflows. `list` names them with what they do; `get` gives one's full `definition` as JSON ({inputs, steps or script, success, trigger}), the same shape `create` and `update` take. To change a workflow, `get` it, change what you need in its definition and send the whole definition back with `update`. `create`, `update` and `delete` show the person what changes and take effect only once they approve; say so. What they approve goes live at once. Run a workflow with run_workflow; to have one written and tested from a goal, use make_script instead.".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "get", "create", "update", "delete"]},
                "name": {"type": "string", "description": "The workflow, for get, update and delete; its name, for create."},
                "new_name": {"type": "string", "description": "With update: a new name for it."},
                "goal": {"type": "string", "description": "What it is for, in a sentence."},
                "definition": {"type": "object", "description": "The whole workflow, as `get` gives it. With update, leave it out to keep the steps."}
            },
            "required": ["action"]
        }),
    }
}

/// A line saying what a call does, for lists: "update: daily planner".
pub fn summary(args: &str) -> String {
    match parse(args) {
        Ok(Call::List) => "list".to_owned(),
        Ok(Call::Get(n) | Call::Delete(n)) => format!("{}: {n}", action(args)),
        Ok(Call::Create(c) | Call::Update(c)) => format!("{}: {}", action(args), c.name),
        Err(_) => args.to_owned(),
    }
}

fn action(args: &str) -> String {
    serde_json::from_str::<Value>(args)
        .ok()
        .and_then(|v| v.get("action")?.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// What a call asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    List,
    Get(String),
    Create(Change),
    Update(Change),
    Delete(String),
}

/// A workflow to make, or the parts of one to change; `None` keeps what it has.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub name: String,
    pub new_name: Option<String>,
    pub goal: Option<String>,
    pub definition: Option<Definition>,
}

/// Reads a call's arguments. Errs, in words the model can act on.
pub fn parse(args: &str) -> Result<Call, String> {
    let v: Value = serde_json::from_str(args).map_err(|_| "the arguments are not JSON")?;
    let text = |key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let name = || text("name").ok_or_else(|| "give the workflow's `name`".to_owned());
    let definition = || -> Result<Option<Definition>, String> {
        let Some(d) = v.get("definition") else {
            return Ok(None);
        };
        let def: Definition = serde_json::from_value(d.clone())
            .map_err(|e| format!("the definition does not read as a workflow: {e}"))?;
        validate(&def).map_err(|why| format!("the definition is not fit to run: {}", why.join(" ")))?;
        Ok(Some(def))
    };
    let change = || -> Result<Change, String> {
        Ok(Change {
            name: name()?,
            new_name: text("new_name"),
            goal: text("goal"),
            definition: definition()?,
        })
    };
    match text("action").as_deref() {
        Some("list") => Ok(Call::List),
        Some("get") => Ok(Call::Get(name()?)),
        Some("delete") => Ok(Call::Delete(name()?)),
        Some("create") => {
            let c = change()?;
            if c.definition.is_none() {
                return Err("give the new workflow's `definition`".to_owned());
            }
            Ok(Call::Create(c))
        }
        Some("update") => {
            let c = change()?;
            if c.new_name.is_none() && c.goal.is_none() && c.definition.is_none() {
                return Err("say what changes: `new_name`, `goal` or `definition`".to_owned());
            }
            Ok(Call::Update(c))
        }
        _ => Err("give an `action`: list, get, create, update or delete".to_owned()),
    }
}

/// The steps in a line each, for the card.
fn steps_said(def: &Definition) -> String {
    if def.is_script() {
        return format!("a script of {} lines", def.script.lines().count());
    }
    let mut said: Vec<String> = def.steps.iter().map(plain).collect();
    if let Trigger::Schedule { .. } = def.trigger {
        said.push("runs on a schedule".to_owned());
    } else if let Trigger::Message(m) = &def.trigger {
        said.push(format!("runs on {} messages", m.channel));
    }
    said.join(" → ")
}

/// The hold on a call that changes a workflow: the card says what changes, or why it will be
/// refused. None for any other call.
pub fn check(name: &str, args: &str) -> Option<Finding> {
    if name != NAME {
        return None;
    }
    let why = match parse(args) {
        Ok(Call::List | Call::Get(_)) => return None,
        Ok(Call::Delete(n)) => format!("It asks to delete the workflow “{n}”."),
        Ok(Call::Create(c)) => format!(
            "It asks to save a new workflow “{}”, live at once: {}.",
            c.name,
            c.definition.as_ref().map(steps_said).unwrap_or_default()
        ),
        Ok(Call::Update(c)) => {
            let mut why = format!("It asks to change the workflow “{}”, live at once.", c.name);
            if let Some(n) = &c.new_name {
                why.push_str(&format!(" New name: “{n}”."));
            }
            if let Some(g) = &c.goal {
                why.push_str(&format!(" Goal: {g}."));
            }
            if let Some(d) = &c.definition {
                why.push_str(&format!(" Steps: {}.", steps_said(d)));
            }
            why
        }
        // It will be refused when run; the card says why meanwhile.
        Err(e) => e,
    };
    Some(Finding {
        rule: RULE,
        why,
        action: Action::Ask,
    })
}

impl App {
    /// Answers the chat's waiting `workflows` calls. A change reaches here only once the person
    /// approved its card (see [`check`]).
    pub(crate) fn run_workflow_tool_calls(&mut self, sid: &str) {
        let Some(agent) = self.roster.owner_of(sid) else {
            return;
        };
        let calls: Vec<(String, String)> = match agent
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .and_then(|s| s.messages.last())
        {
            Some(Message::Assistant { tools, .. }) => tools
                .iter()
                .filter(|t| t.name == NAME && t.output.is_none())
                .map(|t| (t.id.clone(), t.args.clone()))
                .collect(),
            _ => return,
        };
        let agent_id = agent.id.clone();
        for (id, args) in calls {
            let told = parse(&args)
                .and_then(|call| self.workflow_tool_call(&agent_id, call))
                .unwrap_or_else(|why| format!("Error: {why}."));
            self.resolve(sid, &id, told, true);
        }
    }

    fn workflow_tool_call(&mut self, agent_id: &str, call: Call) -> Result<String, String> {
        match call {
            Call::List => Ok(self.workflows_listed(agent_id)),
            Call::Get(name) => {
                let w = self.agents_workflow(agent_id, &name)?;
                let mut text = serde_json::to_string_pretty(&json!({
                    "name": w.name,
                    "goal": w.goal,
                    "live": w.published.is_some(),
                    "unpublished_changes": w.live().is_some_and(|l| l != &w.definition),
                    "definition": w.definition,
                }))
                .map_err(|e| e.to_string())?;
                if text.len() > MOST {
                    text = format!("{}…\n(cut: it is longer than {MOST} characters)", crate::runs::clip(&text, MOST).0);
                }
                Ok(text)
            }
            Call::Create(c) => {
                let name = c.name.clone();
                if self.workflow_name_taken(&name, None) {
                    return Err(format!("a workflow is already called {name:?}; pick another name"));
                }
                let w = Saved {
                    id: crate::model::new_id(),
                    name: name.clone(),
                    goal: c.goal.unwrap_or_default(),
                    definition: c.definition.unwrap_or_default(),
                    created_at: now(),
                    published: None,
                };
                self.save("the workflow", |db| db.insert_workflow(&w));
                self.workflows.push(w.clone());
                self.workflows
                    .sort_by_key(|w| (w.name.to_lowercase(), w.id.clone()));
                self.list_workflow(agent_id, &w.id, true);
                Ok(self.went_live(&w.id, format!("Saved the workflow {name:?}")))
            }
            Call::Update(c) => {
                let mut w = self.agents_workflow(agent_id, &c.name)?;
                if let Some(n) = c.new_name {
                    if self.workflow_name_taken(&n, Some(&w.id)) {
                        return Err(format!("a workflow is already called {n:?}; pick another name"));
                    }
                    w.name = n;
                }
                if let Some(g) = c.goal {
                    w.goal = g;
                }
                if let Some(d) = c.definition {
                    w.definition = d;
                }
                self.save("the workflow", |db| db.update_workflow(&w));
                let (id, name) = (w.id.clone(), w.name.clone());
                if let Some(slot) = self.workflows.iter_mut().find(|s| s.id == id) {
                    *slot = w;
                }
                Ok(self.went_live(&id, format!("Changed the workflow {name:?}")))
            }
            Call::Delete(name) => {
                let w = self.agents_workflow(agent_id, &name)?;
                self.save("the workflow", |db| db.delete_workflow(&w.id));
                self.reload_workflows();
                Ok(format!("Deleted the workflow {:?}.", w.name))
            }
        }
    }

    /// Publishes workflow `id` and says how that went after `done`.
    fn went_live(&mut self, id: &str, done: String) -> String {
        match self.publish_workflow(id) {
            Ok(()) => format!("{done}. It is live."),
            Err(why) => format!(
                "{done} as a draft, but it could not go live, so nothing runs the change yet: {why}"
            ),
        }
    }

    /// One of `agent_id`'s workflows by name, any case; else what to answer, naming its own.
    fn agents_workflow(&self, agent_id: &str, name: &str) -> Result<Saved, String> {
        let yours = self.workflows_for(agent_id);
        if let Some(w) = yours.iter().find(|w| w.name.eq_ignore_ascii_case(name.trim())) {
            return Ok((*w).clone());
        }
        let names: Vec<&str> = yours.iter().map(|w| w.name.as_str()).collect();
        let mut why = match names.is_empty() {
            true => format!("you have no workflow called {name:?}, and none saved"),
            false => format!(
                "you have no workflow called {name:?}; yours are: {}",
                names.join(", ")
            ),
        };
        // Saved, but on other agents' lists: say whose, so the person knows where to go.
        if let Some(w) = self
            .workflows
            .iter()
            .find(|w| w.name.eq_ignore_ascii_case(name.trim()))
        {
            let whose: Vec<String> = self
                .roster
                .runners_of(&w.id)
                .iter()
                .map(|a| a.name.clone())
                .collect();
            why.push_str(&match whose.is_empty() {
                true => format!(". {:?} is saved but no agent has it; the person can give it to you on the Workflows screen", w.name),
                false => format!(
                    ". {:?} belongs to {}; the person can ask that agent, or give it to you too on the Workflows screen",
                    w.name,
                    whose.join(", ")
                ),
            });
        }
        Err(why)
    }

    fn workflows_listed(&self, agent_id: &str) -> String {
        let lines: Vec<String> = self
            .workflows_for(agent_id)
            .into_iter()
            .map(|w| {
                let state = match w.live() {
                    None => "draft only",
                    Some(l) if l != &w.definition => "live, with unpublished changes",
                    Some(_) => "live",
                };
                let goal = match w.goal.trim() {
                    "" => steps_said(&w.definition),
                    g => g.to_owned(),
                };
                format!("- {:?} ({state}): {goal}", w.name)
            })
            .collect();
        match lines.is_empty() {
            true => "You have no saved workflows.".to_owned(),
            false => lines.join("\n"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_are_told_apart_and_only_changes_ask() {
        assert_eq!(parse(r#"{"action":"list"}"#).unwrap(), Call::List);
        assert_eq!(
            parse(r#"{"action":"get","name":" daily planner "}"#).unwrap(),
            Call::Get("daily planner".into())
        );
        assert!(check(NAME, r#"{"action":"get","name":"x"}"#).is_none());
        assert!(check("other", r#"{"action":"delete","name":"x"}"#).is_none());
        let f = check(NAME, r#"{"action":"delete","name":"x"}"#).unwrap();
        assert_eq!((f.rule, f.action), (RULE, Action::Ask));

        let create = r#"{"action":"create","name":"n","definition":{"steps":[{"id":"a","kind":"code","script":"1"}]}}"#;
        assert!(matches!(parse(create).unwrap(), Call::Create(_)));
        assert!(check(NAME, create).unwrap().why.contains("new workflow “n”"));
    }

    #[test]
    fn bad_calls_are_refused_in_words() {
        assert!(parse(r#"{"action":"create","name":"n"}"#).unwrap_err().contains("definition"));
        assert!(parse(r#"{"action":"update","name":"n"}"#).unwrap_err().contains("what changes"));
        assert!(parse(r#"{"action":"get"}"#).unwrap_err().contains("name"));
        assert!(parse(r#"{"action":"create","name":"n","definition":{"steps":7}}"#).is_err());
        // Its card says why it will be refused.
        assert!(check(NAME, r#"{"action":"update","name":"n"}"#).is_some());
    }
}
