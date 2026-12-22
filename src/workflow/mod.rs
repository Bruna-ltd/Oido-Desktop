//! Workflows: something an agent did once, saved as steps that can be run again without a model
//! working out what to do. Modelled on `oido-core`'s workflows (taught from a run, shown as a
//! draft, saved, run), cut down: three step kinds, one version, runs started by you or by an
//! agent, no schedule.

pub mod clock;
pub mod compile;
pub mod cond;
pub mod definition;
pub mod discover;
pub mod editor;
pub mod engine;
#[cfg(test)]
pub mod examples;
pub mod expr;
pub mod layout;
pub mod make_script;
pub mod pause;
pub mod script;
pub mod script_ai;
pub mod script_check;
pub mod template;
pub mod to_script;
pub mod trace;

use definition::Definition;
use engine::StepLog;

/// A saved workflow. It belongs to no agent: the agents that list it (`Agent::workflows`) may run
/// it. `definition` is the draft: what the editor changes and a test run uses. Only `published`
/// runs for real (a schedule, an agent).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Saved {
    pub id: String,
    pub name: String,
    pub goal: String,
    pub definition: Definition,
    pub created_at: i64,
    pub published: Option<Published>,
}

/// How the Workflows page orders its list.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Sort {
    #[default]
    Newest,
    Oldest,
    Name,
}

impl Sort {
    pub const ALL: [Sort; 3] = [Sort::Newest, Sort::Oldest, Sort::Name];

    pub fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest",
            Self::Oldest => "Oldest",
            Self::Name => "Name",
        }
    }

    /// The workflows whose name or purpose holds `query` (any case), in this order.
    pub fn of<'a>(self, all: &'a [Saved], query: &str) -> Vec<&'a Saved> {
        let q = query.trim().to_lowercase();
        let mut out: Vec<&Saved> = all
            .iter()
            .filter(|w| {
                q.is_empty()
                    || w.name.to_lowercase().contains(&q)
                    || w.goal.to_lowercase().contains(&q)
            })
            .collect();
        match self {
            Self::Newest => out.sort_by_key(|w| std::cmp::Reverse(w.created_at)),
            Self::Oldest => out.sort_by_key(|w| w.created_at),
            Self::Name => out.sort_by_key(|w| w.name.to_lowercase()),
        }
        out
    }
}

/// The copy of a workflow that is live, and when it went live.
#[derive(Clone, PartialEq, Debug)]
pub struct Published {
    pub definition: Definition,
    pub at: i64,
}

impl Saved {
    /// What runs for real: the published copy, or nothing if it was never published.
    pub fn live(&self) -> Option<&Definition> {
        self.published.as_ref().map(|p| &p.definition)
    }

    /// This workflow with its draft published as it is, for tests that run one.
    #[cfg(test)]
    pub fn published_as_is(mut self) -> Saved {
        self.published = Some(Published {
            definition: self.definition.clone(),
            at: 0,
        });
        self
    }

    /// The draft has changed since it was published (or was never published).
    pub fn has_unpublished_changes(&self) -> bool {
        self.live() != Some(&self.definition)
    }
}

/// What the draft changes from the published copy, a line each: inputs, steps added, taken out or
/// changed (by id; a container counts as changed only for its own fields, not for what is inside
/// it), steps moved, and what counts as done and what starts it.
pub fn changes(live: &Definition, draft: &Definition) -> Vec<String> {
    use definition::{Step, each_step, plain};
    let mut out = Vec::new();
    for (name, input) in &draft.inputs {
        match live.inputs.get(name) {
            None => out.push(format!("Input {name} added")),
            Some(was) if was != input => out.push(format!("Input {name} changed")),
            Some(_) => {}
        }
    }
    for name in live
        .inputs
        .keys()
        .filter(|n| !draft.inputs.contains_key(*n))
    {
        out.push(format!("Input {name} taken out"));
    }
    // A step's own fields, without the steps inside it.
    let own = |s: &Step| Step {
        then: Vec::new(),
        otherwise: Vec::new(),
        cases: s
            .cases
            .iter()
            .map(|c| definition::Case {
                when: c.when.clone(),
                steps: Vec::new(),
            })
            .collect(),
        default: Vec::new(),
        steps: Vec::new(),
        catch: Vec::new(),
        branches: s
            .branches
            .iter()
            .map(|b| definition::Branch {
                name: b.name.clone(),
                steps: Vec::new(),
            })
            .collect(),
        ..s.clone()
    };
    let steps = |d: &Definition| {
        let mut all: Vec<Step> = Vec::new();
        each_step(&d.steps, &mut |s| all.push(own(s)));
        all
    };
    let (was, now) = (steps(live), steps(draft));
    for s in &now {
        match was.iter().find(|w| w.id == s.id) {
            None => out.push(format!("Added: {}", plain(s))),
            Some(w) if w != s => out.push(format!("Changed: {}", plain(s))),
            Some(_) => {}
        }
    }
    for w in was.iter().filter(|w| !now.iter().any(|s| s.id == w.id)) {
        out.push(format!("Taken out: {}", plain(w)));
    }
    let order = |a: &[Step], b: &[Step]| -> Vec<String> {
        a.iter()
            .filter(|s| b.iter().any(|o| o.id == s.id))
            .map(|s| s.id.clone())
            .collect()
    };
    if order(&was, &now) != order(&now, &was) {
        out.push("Some steps were moved".to_owned());
    }
    if live.success != draft.success {
        out.push("What counts as done changed".to_owned());
    }
    if live.trigger != draft.trigger {
        out.push("What starts it changed".to_owned());
    }
    out
}

/// A workflow just learned from a chat and not saved yet. Nothing runs from a draft.
#[derive(Clone, PartialEq, Debug)]
pub struct Draft {
    pub session_id: String,
    pub agent_id: String,
    pub name: String,
    pub goal: String,
    pub definition: Definition,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunStatus {
    Running,
    /// Stopped at a `wait`. Not stored as a status: a run is waiting if it has a [`Pause`].
    Waiting,
    Succeeded,
    Failed,
    Stopped,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    pub fn parse(s: &str) -> RunStatus {
        match s {
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            "waiting" => Self::Waiting,
            _ => Self::Running,
        }
    }
}

/// What a waiting run is waiting for.
#[derive(Clone, PartialEq, Debug)]
pub struct Pause {
    /// The id of the `wait` step.
    pub step: String,
    /// What it asks you, or says it waits for.
    pub prompt: String,
    /// When a delay is over, in seconds since the epoch; none for an approval.
    pub until: Option<i64>,
}

/// One execution of a workflow.
#[derive(Clone, PartialEq, Debug)]
pub struct RunRecord {
    pub id: String,
    pub workflow_id: String,
    /// The agent that ran it, whose model and tools it uses; `None` once that agent is deleted.
    pub agent_id: Option<String>,
    /// What started it: "you" (the Workflows page) or "agent".
    pub started_by: String,
    pub status: RunStatus,
    /// The values it started with, as JSON text.
    pub inputs: String,
    pub output: String,
    pub failed_step: String,
    pub error: String,
    pub steps: Vec<StepLog>,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    /// Set while it waits at a `wait`.
    pub pause: Option<Pause>,
}

/// What marks text as a copied workflow, and which shape of it.
const EXPORT_MARK: &str = "oido_workflow";

/// A workflow as text to copy elsewhere: its name, goal and steps, as JSON.
pub fn export(name: &str, goal: &str, definition: &Definition) -> String {
    let all = serde_json::json!({
        EXPORT_MARK: 1,
        "name": name,
        "goal": goal,
        "definition": definition,
    });
    serde_json::to_string_pretty(&all).unwrap_or_default()
}

/// A workflow from text made by [`export`] (or a bare definition): its name, goal and steps, if
/// they are a workflow that passes the check. It is someone else's text, so it starts by hand: a
/// schedule it came with is dropped.
pub fn import(text: &str) -> Result<(String, String, Definition), String> {
    let value: serde_json::Value = serde_json::from_str(text.trim())
        .map_err(|_| "What is copied is not a workflow: it is not JSON.".to_owned())?;
    let (name, goal, def) = match value.get(EXPORT_MARK) {
        Some(_) => (
            value["name"].as_str().unwrap_or_default().to_owned(),
            value["goal"].as_str().unwrap_or_default().to_owned(),
            value["definition"].clone(),
        ),
        None => (String::new(), String::new(), value),
    };
    let mut def: Definition = serde_json::from_value(def)
        .map_err(|e| format!("What is copied is not a workflow: {e}."))?;
    def.trigger = definition::Trigger::Manual;
    definition::validate(&def)
        .map_err(|bad| format!("The copied workflow has problems: {}", bad.join("; ")))?;
    Ok((name.trim().to_owned(), goal.trim().to_owned(), def))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod exchange_tests {
    use super::*;

    #[test]
    fn the_changes_from_the_published_copy_are_said_a_line_each() {
        let d = |v: serde_json::Value| -> Definition { serde_json::from_value(v).unwrap() };
        let live = d(serde_json::json!({
            "inputs": {"folder": {"type": "string"}},
            "steps": [
                {"id": "ls", "kind": "tool", "tool": "shell", "args": {"command": "ls"}},
                {"id": "if", "kind": "if", "cond": "true", "then": [
                    {"id": "say", "kind": "generate", "instruction": "hi"}]},
                {"id": "old", "kind": "set", "bind": "x", "values": {"k": "1"}}
            ],
            "success": "listed"
        }));
        assert!(changes(&live, &live).is_empty());
        let draft = d(serde_json::json!({
            "inputs": {"folder": {"type": "string"}, "n": {"type": "number"}},
            "steps": [
                {"id": "if", "kind": "if", "cond": "true", "then": [
                    {"id": "say", "kind": "generate", "instruction": "hello"}]},
                {"id": "ls", "kind": "tool", "tool": "shell", "args": {"command": "ls"}},
                {"id": "new", "kind": "wait", "seconds": 5}
            ],
            "success": "listed"
        }));
        let got = changes(&live, &draft);
        assert_eq!(
            got,
            [
                "Input n added",
                "Changed: Ask the AI: hello",
                "Added: Wait 5 seconds",
                "Taken out: Remember k",
                "Some steps were moved",
            ],
            "the if itself did not change, only what is inside it"
        );
    }

    #[test]
    fn a_copied_workflow_comes_back_the_same_without_its_schedule() {
        let mut def: Definition = serde_json::from_value(serde_json::json!({
            "steps": [{"id": "a", "kind": "tool", "tool": "shell", "args": {"command": "ls"},
                       "notes": "look", "retries": 1}],
            "success": "listed"
        }))
        .unwrap_or_default();
        let text = export("Look", "See what is there", &def);
        assert_eq!(
            import(&text),
            Ok((
                "Look".to_owned(),
                "See what is there".to_owned(),
                def.clone()
            ))
        );
        def.trigger = definition::Trigger::Schedule {
            timing: crate::schedule::timing::Timing::Once(0),
            inputs: serde_json::Map::new(),
        };
        let (_, _, back) = import(&export("x", "", &def)).unwrap_or_default();
        assert_eq!(back.trigger, definition::Trigger::Manual);
        // A bare definition is a workflow too; anything else says why not.
        assert!(
            import(r#"{"steps": [{"id": "a", "kind": "set", "bind": "x", "values": {"k": "1"}}]}"#)
                .is_ok()
        );
        assert!(import("hello").unwrap_err().contains("not JSON"));
        assert!(
            import(r#"{"steps": []}"#)
                .unwrap_err()
                .contains("at least one step")
        );
    }
}

impl RunRecord {
    /// The record with the secrets in what it shows (its inputs, output, error and each step's
    /// line, output and error) replaced by placeholders, as it is to be kept. A waiting run's
    /// snapshot is not this: it needs the real values to go on.
    pub fn redacted(&self) -> RunRecord {
        use crate::guard::secrets::redact;
        let mut r = self.clone();
        for text in [&mut r.inputs, &mut r.output, &mut r.error] {
            *text = redact(text);
        }
        for step in &mut r.steps {
            step.what = redact(&step.what);
            step.output = redact(&step.output);
            if let Some(e) = &mut step.error {
                *e = redact(e);
            }
        }
        r
    }
}

#[cfg(test)]
mod sort_tests {
    use super::*;

    fn named(name: &str, goal: &str, at: i64) -> Saved {
        Saved {
            name: name.into(),
            goal: goal.into(),
            created_at: at,
            ..Saved::default()
        }
    }

    #[test]
    fn the_list_is_searched_by_name_or_purpose_and_put_in_order() {
        let all = [
            named("Tidy downloads", "", 2),
            named("backup notes", "copies the Notes folder", 3),
            named("Changelog", "", 1),
        ];
        let names = |s: Sort, q: &str| -> Vec<&str> {
            s.of(&all, q).iter().map(|w| w.name.as_str()).collect()
        };
        assert_eq!(
            names(Sort::Newest, ""),
            ["backup notes", "Tidy downloads", "Changelog"]
        );
        assert_eq!(
            names(Sort::Oldest, ""),
            ["Changelog", "Tidy downloads", "backup notes"]
        );
        assert_eq!(
            names(Sort::Name, ""),
            ["backup notes", "Changelog", "Tidy downloads"]
        );
        assert_eq!(names(Sort::Name, " NOTES "), ["backup notes"]);
        assert!(names(Sort::Name, "zzz").is_empty());
    }
}
