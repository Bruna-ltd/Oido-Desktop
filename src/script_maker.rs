//! The `make_script` tool on the app's side: it hands [`crate::workflow::make_script`] the agent's
//! model, TypeSafe and a test run, one stage at a time (pick and write on a worker, the test run as
//! a workflow run, the judge on a worker), and saves what passes (see `docs/script-builder.md`, P4).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Map, Value, json};

use crate::app::{App, now};
use crate::command::Finish;
use crate::completion::ToolSpec;
use crate::flows::{Go, Prep};
use crate::models::ModelRef;
use crate::store::Counted;
use crate::usage::Source;
use crate::workflow::definition::Definition;
use crate::workflow::engine::{Ending, Outcome, Usage};
use crate::workflow::make_script::{self, Draft, FAKED, PASS, ROUNDS, Start};
use crate::workflow::script_check::{self, ToolInfo, Ty};
use crate::workflow::{Saved, engine};

pub const NAME: &str = "make_script";

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: NAME.into(),
        description: "Build a script the person can run again later, and save it as one of your workflows. Use it whenever they ask for a script, an automation, or something to run again or on a schedule; do not write Python, bash or other code for them yourself unless they ask for a file in a specific language. Say in `goal` what the script should do and give back, and everything that matters (sites, accounts, what to keep, how the result should look), but not how to build it: no languages, libraries, commands or files, since the app writes and runs the script itself. the script is written from `goal` alone, tested and checked before it is saved, which takes a minute. You get back its name, what it takes and what its test gave; run it later with run_workflow.".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "goal": {"type": "string", "description": "What the script should do, in full."},
                "name": {"type": "string", "description": "A short name for it, if the person gave one."},
                "update": {"type": "string", "description": "The name of one of your script workflows to change instead of making a new one; `goal` then says what it should do now."}
            },
            "required": ["goal"]
        }),
    }
}

/// A line saying what a call is, for lists: its goal.
pub fn summary(args: &str) -> String {
    serde_json::from_str::<Value>(args)
        .ok()
        .and_then(|v| v.get("goal").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| args.to_owned())
}

/// One `make_script` call on its way through.
struct Making {
    sid: String,
    call: String,
    agent_id: String,
    goal: String,
    name: Option<String>,
    /// The tools the writer is shown: all the person's, then those TypeSafe picked.
    tools: Vec<ToolInfo>,
    /// For the writer's and the judge's calls: the agent's model.
    model: Prep,
    typesafe: Option<zeroize::Zeroizing<String>>,
    cancel: Arc<AtomicBool>,
    /// Rounds of write, test and judge done.
    round: usize,
    /// The last draft and what was wrong with it, for the next round.
    last: Option<(Draft, String)>,
    /// The saved script being changed (`update`): its workflow's id and what it is now.
    base: Option<(String, Draft)>,
    usage: Usage,
}

impl Making {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// A model call that counts what it used, tried once more when it fails (a provider that cuts
    /// a long reply off often answers the next time).
    fn ask(&self, used: &RefCell<Usage>, system: &str, message: &str) -> Result<String, String> {
        let c = crate::flows::ask(&self.model, &self.cancel, system, message).or_else(|_| {
            if self.stopped() {
                return Err("Stopped.".to_owned());
            }
            crate::flows::ask(&self.model, &self.cancel, system, message)
        })?;
        used.borrow_mut().add(Usage {
            calls: 1,
            input: c.tokens.input.unwrap_or(0),
            output: c.tokens.output.unwrap_or(0),
            cache_read: c.tokens.cache_read.unwrap_or(0),
            cache_write: c.tokens.cache_write.unwrap_or(0),
        });
        Ok(c.text)
    }
}

/// The test run's stand-in for a call that would change something: reads and commands are made,
/// the rest is faked.
fn dry(name: &str, args: &Value) -> Option<Value> {
    let reads = name == crate::tools::SHELL
        || (name == crate::connector::NAME
            && crate::connector::kind(name, &args.to_string())
                == Some(crate::connector::approvals::Kind::Read));
    (!reads).then(|| Value::String(FAKED.to_owned()))
}

impl App {
    pub(crate) fn start_make_script(&mut self, sid: &str, call: &str, args: &str) {
        let v: Value = serde_json::from_str(args).unwrap_or(Value::Null);
        let text = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let started = (|| {
            let goal = text("goal").ok_or("say in `goal` what the script should do")?;
            let agent_id = self
                .roster
                .owner_of(sid)
                .map(|a| a.id.clone())
                .ok_or("this chat has no agent")?;
            let model = self.prepare_model(&agent_id)?;
            let base = match text("update") {
                Some(name) => Some(self.script_to_change(&agent_id, &name)?),
                None => None,
            };
            Ok::<_, String>((goal, agent_id, model, base))
        })();
        let (goal, agent_id, model, base) = match started {
            Ok(s) => s,
            Err(why) => {
                self.resolve(sid, call, format!("Error: {why}"), true);
                self.start_next_command(sid);
                return;
            }
        };
        let job = Making {
            sid: sid.to_owned(),
            call: call.to_owned(),
            agent_id,
            goal,
            name: text("name"),
            tools: self.build_script_tools(),
            model,
            typesafe: self
                .typesafe_connected()
                .then(|| self.typesafe_key().ok())
                .flatten(),
            cancel: self.track(sid, call),
            round: 0,
            last: None,
            base,
            usage: Usage::default(),
        };
        self.make_write(job, true);
    }

    /// Picks the tools, the first time, and has the model write the script.
    fn make_write(&mut self, job: Making, first: bool) {
        let picking = first && job.typesafe.is_some();
        self.make_stage(
            &job,
            if picking {
                format!("Picking tools 0/{}…", job.tools.len())
            } else {
                format!("Writing the script (round {} of {ROUNDS})…", job.round + 1)
            },
        );
        self.spawn(
            move || {
                let mut job = job;
                if first && let Some(key) = &job.typesafe {
                    let ask = |state: &str, qs: &[(&str, &str)]| {
                        crate::typesafe::probabilities(
                            &crate::typesafe::Backend::typesafe(crate::typesafe::BASE, key),
                            state,
                            qs,
                            std::time::Duration::from_secs(60),
                        )
                    };
                    let (sid, call) = (job.sid.clone(), job.call.clone());
                    let done = move |n: usize, of: usize| {
                        let (sid, call) = (sid.clone(), call.clone());
                        crate::app::on_ui_thread(move |app| {
                            app.set_stage(&sid, &call, format!("Picking tools {n}/{of}…"));
                        });
                    };
                    job.tools =
                        make_script::pick(&job.goal, std::mem::take(&mut job.tools), &ask, &done);
                    let (sid, call, kept) = (job.sid.clone(), job.call.clone(), job.tools.len());
                    crate::app::on_ui_thread(move |app| {
                        app.set_stage(
                            &sid,
                            &call,
                            format!("Writing the script with {kept} tools (round 1 of {ROUNDS})…"),
                        );
                    });
                }
                let used = RefCell::new(Usage::default());
                let model = |s: &str, m: &str| job.ask(&used, s, m);
                let result = |t: &str| script_check::builtin_result(t).unwrap_or(Ty::Any);
                let start = match (&job.last, &job.base) {
                    (Some((d, wrong)), _) => Start::Fix(d, wrong),
                    (None, Some((_, d))) => Start::Change(d),
                    (None, None) => Start::Scratch,
                };
                let written = make_script::write(&model, &job.goal, &job.tools, &result, start);
                job.usage.add(used.into_inner());
                (job, written)
            },
            |app, (job, written)| app.make_test(job, written),
        );
    }

    /// Runs what was written as a dry run with its default inputs.
    fn make_test(&mut self, job: Making, written: Result<(Draft, Vec<String>), String>) {
        if job.stopped() {
            return self.make_finish(
                job,
                Finish::Stopped("Stopped before the script was made.".into()),
            );
        }
        let (draft, wrong) = match written {
            Ok(w) => w,
            Err(why) => return self.make_failed(job, &why),
        };
        if !wrong.is_empty() {
            let why = format!("The code still has problems:\n{}", wrong.join("\n"));
            return self.make_again(job, draft, (why.clone(), why));
        }
        let def = Definition {
            script: draft.code.clone(),
            inputs: draft.inputs.clone(),
            ..Definition::default()
        };
        let ready = (|| {
            let mut prep = self.prep_run(
                &def,
                None,
                &job.agent_id,
                crate::guard::ask::Where::Chat(job.sid.clone()),
                NAME,
            )?;
            prep.dry = Some(Arc::new(dry));
            prep.outside = self.tainted.get(&job.sid).cloned();
            let given = make_script::defaults(&draft);
            let inputs = engine::bind_inputs(&def, given.as_object().unwrap_or(&Map::new()))?;
            Ok::<_, String>((prep, inputs))
        })();
        let (prep, inputs) = match ready {
            Ok(r) => r,
            Err(why) => {
                let why = format!("It cannot run: {why}");
                return self.make_again(job, draft, (why.clone(), why));
            }
        };
        let cancel = Arc::clone(&job.cancel);
        let round = job.round + 1;
        self.make_stage(&job, format!("Testing, writes faked (round {round})…"));
        let (sid, call) = (job.sid.clone(), job.call.clone());
        let watch: crate::flows::Watch = Arc::new(move |steps| {
            let (sid, call) = (sid.clone(), call.clone());
            let last = steps.last().map(|s| s.what.clone()).unwrap_or_default();
            let (last, _) = crate::runs::clip(&last, 80);
            crate::app::on_ui_thread(move |app| {
                app.set_stage(
                    &sid,
                    &call,
                    format!(
                        "Testing, writes faked (round {round}): {} calls, last {last}",
                        steps.len()
                    ),
                );
            });
        });
        self.spawn_flow(
            prep,
            def,
            Go::Fresh(inputs),
            cancel,
            Some(watch),
            move |app, o| {
                app.make_judge(job, draft, o);
            },
        );
    }

    /// Has TypeSafe, or else the model, judge the test run against the goal.
    fn make_judge(&mut self, mut job: Making, draft: Draft, o: Outcome) {
        job.usage.add(o.usage);
        if job.stopped() || o.ending == Ending::Stopped {
            return self.make_finish(
                job,
                Finish::Stopped("Stopped while the script was tested.".into()),
            );
        }
        let full = make_script::report(&job.goal, &o, make_script::FOR_WRITER);
        let report = make_script::report(&job.goal, &o, make_script::FOR_JUDGE);
        if o.ending != Ending::Succeeded {
            return self.make_again(job, draft, (full, report));
        }
        self.make_stage(&job, "Judging the test against the goal…".to_owned());
        self.spawn(
            move || {
                let used = RefCell::new(Usage::default());
                let score = match &job.typesafe {
                    Some(key) => crate::typesafe::probabilities(
                        &crate::typesafe::Backend::typesafe(crate::typesafe::BASE, key),
                        make_script::judge_state(&job.goal, &o),
                        &make_script::JUDGE_QUESTIONS,
                        std::time::Duration::from_secs(60),
                    )
                    .map(|p| make_script::verdict(&p)),
                    None => job
                        .ask(&used, make_script::JUDGE_SYSTEM, &report)
                        .map(|r| make_script::yes(&r))
                        .map(|p| (p >= PASS, p, format!("Judged {p:.2} (needs {PASS})."))),
                };
                job.usage.add(used.into_inner());
                (job, draft, o, full, report, score)
            },
            |app, (job, draft, o, full, report, score)| match score {
                Err(why) => app.make_failed(job, &format!("The test could not be judged: {why}")),
                Ok((true, p, _)) => app.make_save(job, draft, &o, p),
                Ok((false, _, said)) => {
                    let verdict = format!("{said} It does not do the goal well enough.");
                    // The verdict first, so it is never what a cut leaves out.
                    app.make_again(
                        job,
                        draft,
                        (format!("{verdict}\n{full}"), format!("{verdict}\n{report}")),
                    );
                }
            },
        );
    }

    /// Writes it again with what went wrong, while rounds are left. `wrong` is said in full for
    /// the writer and short for the agent, should it be the last.
    fn make_again(&mut self, mut job: Making, draft: Draft, (wrong, short): (String, String)) {
        job.round += 1;
        if job.round >= ROUNDS {
            let why = format!("after {ROUNDS} tries it still did not work. Last: {short}");
            return self.make_failed(job, &why);
        }
        job.last = Some((draft, wrong));
        self.make_write(job, false);
    }

    fn make_failed(&mut self, job: Making, why: &str) {
        let (why, _) = crate::runs::clip(why, 3000);
        self.make_finish(job, Finish::Done(format!("No script was saved: {why}")));
    }

    /// Saves the script among the agent's workflows and tells the agent about it.
    fn make_save(&mut self, job: Making, draft: Draft, o: &Outcome, score: f64) {
        let changed = job.base.as_ref().and_then(|(id, _)| {
            let w = self.workflows.iter_mut().find(|w| &w.id == id)?;
            // Only the code, its inputs and what it says change: its trigger and the rest stay.
            w.goal = draft.summary.clone();
            w.definition.script = draft.code.clone();
            w.definition.inputs = draft.inputs.clone();
            Some(w.clone())
        });
        let (w, verb) = match changed {
            Some(w) => {
                self.save("make_script", |db| db.update_workflow(&w));
                (w, "Changed")
            }
            None => {
                let wanted = job
                    .name
                    .clone()
                    .or_else(|| Some(draft.name.clone()).filter(|n| !n.is_empty()))
                    .unwrap_or_else(|| "Script".to_owned());
                let mut name = wanted.clone();
                let mut n = 2;
                while self.workflow_name_taken(&name, None) {
                    name = format!("{wanted} {n}");
                    n += 1;
                }
                let w = Saved {
                    id: crate::model::new_id(),
                    name,
                    goal: draft.summary.clone(),
                    definition: Definition {
                        script: draft.code.clone(),
                        inputs: draft.inputs.clone(),
                        ..Definition::default()
                    },
                    created_at: now(),
                    published: None,
                };
                self.save("make_script", |db| db.insert_workflow(&w));
                self.workflows.push(w.clone());
                self.list_workflow(&job.agent_id, &w.id, true);
                (w, "Saved")
            }
        };
        let name = w.name.clone();
        // Published as made, so agents and schedules run it at once.
        if let Err(why) = self.publish_workflow(&w.id) {
            let told = format!(
                "{verb} the script workflow {name:?} as a draft, but it could not go live, so nothing runs it yet: {why}"
            );
            return self.make_finish(job, Finish::Done(told));
        }
        let mut told = format!("{verb} the script workflow {name:?}: {}", draft.summary);
        if !draft.inputs.is_empty() {
            let inputs: Vec<String> = draft
                .inputs
                .iter()
                .map(|(k, i)| match &i.default {
                    Some(d) => format!("{k} (default {d})"),
                    None => k.clone(),
                })
                .collect();
            told.push_str(&format!("\nInputs: {}", inputs.join(", ")));
        }
        let beyond = self.tools_beyond(&job.agent_id, &draft.code);
        if !beyond.is_empty() {
            told.push_str(&format!(
                "\nIt uses tools you were not given: {}",
                beyond.join(", ")
            ));
        }
        let (result, _) = crate::runs::clip(o.output.trim(), 2000);
        told.push_str(&format!(
            "\nIts test (writes faked) passed, judged {score:.2}, and gave:\n{result}\nRun it with run_workflow."
        ));
        self.make_finish(job, Finish::Done(told));
    }

    /// Shows what call `call` in chat `sid` is doing now, while it runs.
    pub(crate) fn set_stage(&mut self, sid: &str, call: &str, stage: String) {
        if let Some(job) = self.commands.get_mut(sid).filter(|j| j.call == call) {
            job.stage = Some(stage);
        }
    }

    fn make_stage(&mut self, job: &Making, stage: String) {
        self.set_stage(&job.sid, &job.call, stage);
    }

    /// The script workflow called `name` that agent `agent_id` may run, to change.
    fn script_to_change(&self, agent_id: &str, name: &str) -> Result<(String, Draft), String> {
        let w = self
            .workflows_for(agent_id)
            .into_iter()
            .find(|w| w.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("you have no workflow called {name:?} to update"))?;
        let def = w.live().unwrap_or(&w.definition);
        if !def.is_script() {
            return Err(format!(
                "{name:?} is a workflow of steps, not a script; make a new script instead"
            ));
        }
        Ok((
            w.id.clone(),
            Draft {
                name: w.name.clone(),
                summary: w.goal.clone(),
                inputs: def.inputs.clone(),
                code: def.script.clone(),
            },
        ))
    }

    /// The tools `code` calls that agent `agent_id` was not given.
    fn tools_beyond(&self, agent_id: &str, code: &str) -> Vec<String> {
        let Some(agent) = self.roster.agent_ref(agent_id) else {
            return Vec::new();
        };
        let offered = crate::tools::offered(
            &agent.tools,
            self.answerers(),
            &crate::mcp::specs(&self.mcp.servers),
        );
        crate::workflow::script::uses(code)
            .tools
            .into_iter()
            .filter(|t| !offered.iter().any(|o| &o.name == t))
            .collect()
    }

    fn make_finish(&mut self, job: Making, finish: Finish) {
        let model = ModelRef::new(&job.model.provider, &job.model.model);
        let agent_name = self
            .roster
            .agent_ref(&job.agent_id)
            .map(|a| a.name.clone())
            .unwrap_or_default();
        let who = Counted {
            model: &model,
            agent_id: &job.agent_id,
            agent_name: &agent_name,
            source: Source::Workflow,
        };
        self.count_flow_usage(now(), job.usage, &who);
        self.command_done(&job.sid, &job.call, finish);
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::time::Duration;

    use rune::TextEdit;

    use crate::testing::{EVENTS, TempDb, app_with_server, call_stream, text_stream};

    fn draft(word: &str) -> &'static str {
        Box::leak(
            format!(
                "```json\n{{\"name\": \"Hello\", \"summary\": \"Says hello\", \"inputs\": {{\"who\": {{\"type\": \"string\", \"default\": \"{word}\"}}}}}}\n```\n```rhai\nshell(#{{ command: `echo ${{quoted(inputs.who)}}` }}).stdout.trimmed()\n```"
            )
            .into_boxed_str(),
        )
    }

    #[test]
    fn a_script_is_written_tested_judged_written_again_and_saved_for_the_agent() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream(super::NAME, serde_json::json!({"goal": "say hello"})),
                ),
                (200, EVENTS, text_stream(draft("nope"))),
                (200, EVENTS, text_stream("No.")),
                (200, EVENTS, text_stream(draft("hello"))),
                (200, EVENTS, text_stream("Yes")),
                (200, EVENTS, text_stream("Saved it.")),
            ],
        );
        app.composer.edit = TextEdit::new("make me a script that says hello");
        app.send();
        let next = || {
            seen.recv_timeout(Duration::from_secs(5))
                .expect("a request")
        };
        let chat = next();
        assert!(chat.contains(super::NAME), "every agent has the tool");
        let writer = next();
        assert!(
            writer.contains("never write python") && writer.contains("goal: say hello"),
            "{writer}"
        );
        assert!(
            !writer.contains("make me a script"),
            "the writer sees the goal alone"
        );
        let judge = next();
        assert!(judge.contains("result:\\nnope"), "{judge}");
        let again = next();
        assert!(
            again.contains("judged 0.00") && again.contains("your last script"),
            "{again}"
        );
        let _ = next();
        let told = next();
        assert!(
            told.contains("saved the script workflow \\\"hello\\\""),
            "{told}"
        );
        assert!(told.contains("who (default \\\"hello\\\")"), "{told}");

        let w = app.workflows.iter().find(|w| w.name == "Hello").unwrap();
        assert!(w.definition.is_script() && w.live().is_some());
        assert!(app.current().unwrap().workflows.contains(&w.id));
        assert!(app.commands.is_empty());
    }

    #[test]
    fn update_changes_a_saved_script_in_place_starting_from_its_code() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream(
                        super::NAME,
                        serde_json::json!({"goal": "say hi", "update": "hello"}),
                    ),
                ),
                (200, EVENTS, text_stream(draft("hi"))),
                (200, EVENTS, text_stream("yes")),
                (200, EVENTS, text_stream("Changed it.")),
            ],
        );
        let me = app.current().unwrap().id.clone();
        let old = crate::workflow::Saved {
            id: crate::model::new_id(),
            name: "Hello".into(),
            goal: "Says hello".into(),
            definition: crate::workflow::definition::Definition {
                script: "\"hello-from-before\"\n".into(),
                ..Default::default()
            },
            created_at: 0,
            published: None,
        };
        app.save("w", |db| db.insert_workflow(&old));
        app.workflows.push(old.clone());
        app.list_workflow(&me, &old.id, true);
        app.composer.edit = TextEdit::new("make my hello script say hi");
        app.send();
        let next = || {
            seen.recv_timeout(Duration::from_secs(5))
                .expect("a request")
        };
        let _ = next();
        let writer = next();
        assert!(
            writer.contains("the script now") && writer.contains("hello-from-before"),
            "{writer}"
        );
        let _ = next();
        let told = next();
        assert!(
            told.contains("changed the script workflow \\\"hello\\\""),
            "{told}"
        );
        assert_eq!(app.workflows.len(), 1, "no second workflow");
        let w = &app.workflows[0];
        assert_eq!(w.id, old.id);
        assert!(w.live().unwrap().script.contains("quoted(inputs.who)"));
        let mut later = db.open();
        later.load_workflows();
        assert_eq!(later.workflows.len(), 1);
        assert!(later.workflows[0].live().unwrap().script.contains("quoted"));
    }

    #[test]
    fn a_model_call_that_fails_is_tried_once_more() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    EVENTS,
                    call_stream(super::NAME, serde_json::json!({"goal": "say hello"})),
                ),
                (500, "application/json", "{}"),
                (200, EVENTS, text_stream(draft("hello"))),
                (200, EVENTS, text_stream("yes")),
                (200, EVENTS, text_stream("Saved it.")),
            ],
        );
        app.composer.edit = TextEdit::new("make me a script that says hello");
        app.send();
        for _ in 0..4 {
            let _ = seen
                .recv_timeout(Duration::from_secs(5))
                .expect("a request");
        }
        let told = seen
            .recv_timeout(Duration::from_secs(5))
            .expect("a request");
        assert!(told.contains("saved the script workflow"), "{told}");
    }
}

/// P4.3: `make_script`'s TypeSafe questions against the live API, to tune [`make_script::KEEP`] and
/// the judge's bars. Run with `TYPESAFE_API_KEY=… cargo test typesafe_probe -- --ignored --nocapture`.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::print_stdout)]
mod probe {
    use crate::workflow::engine::{Ending, Outcome, StepLog};
    use crate::workflow::make_script::{self, KEEP};
    use crate::workflow::script_check::ToolInfo;

    const GOAL: &str = "Fetch the latest news headlines and articles from kibrispostasi.com, pick the most recent ones, and produce a concise summary of each in plain text, as a list with headline, short summary and link, about 10 items, in English.";

    fn key() -> Option<String> {
        std::env::var("TYPESAFE_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())
    }

    #[test]
    #[ignore = "asks TypeSafe; set TYPESAFE_API_KEY and run with --ignored --nocapture"]
    fn typesafe_probe_picks_tools_for_a_news_script() {
        let Some(key) = key() else {
            return println!("TYPESAFE_API_KEY not set; skipped");
        };
        // What the app offers a script (see `build_script_tools`), less MCP servers and delegate.
        let mut tools: Vec<ToolInfo> = crate::tools::registered()
            .into_iter()
            .filter(|t| {
                crate::workflow::definition::STEP_TOOLS.contains(&t.name.as_str())
                    || crate::typesafe::is_tool(&t.name)
                    || t.name == crate::connector::NAME
            })
            .map(|t| ToolInfo {
                name: t.name,
                description: t.description,
                schema: t.schema,
            })
            .collect();
        for e in crate::extensions::ALL {
            let server = crate::extensions::id_of(*e);
            tools.extend(e.tools().into_iter().map(|t| ToolInfo {
                name: format!("{}{server}__{}", crate::mcp::PREFIX, t.name),
                description: t.description.to_owned(),
                schema: t.schema,
            }));
        }
        let seen = std::sync::Mutex::new(Vec::new());
        let ask = |state: &str, qs: &[(&str, &str)]| {
            let got = crate::typesafe::probabilities(
                &crate::typesafe::Backend::typesafe(crate::typesafe::BASE, &key),
                state,
                qs,
                std::time::Duration::from_secs(60),
            )?;
            let mut s = seen.lock().unwrap();
            for ((_, q), p) in qs.iter().zip(&got) {
                let name = q
                    .split_whitespace()
                    .nth(12)
                    .unwrap_or(q)
                    .trim_end_matches('?');
                s.push((*p, name.to_owned()));
            }
            Ok(got)
        };
        let n = tools.len();
        let kept = make_script::pick(GOAL, tools, &ask, &|_, _| {});
        let mut seen = seen.into_inner().unwrap();
        seen.sort_by(|a, b| b.0.total_cmp(&a.0));
        println!("{} of {n} tools kept at KEEP {KEEP}:", kept.len());
        for (p, name) in &seen {
            println!("{} {p:.3} {name}", if *p >= KEEP { "KEEP" } else { "    " });
        }
        assert!(!seen.is_empty(), "TypeSafe answered nothing");
    }

    fn outcome(output: &str, calls: &[(&str, &str)]) -> Outcome {
        Outcome {
            ending: Ending::Succeeded,
            output: output.to_owned(),
            steps: calls
                .iter()
                .enumerate()
                .map(|(i, (what, out))| StepLog {
                    id: format!("line {}", i + 1),
                    kind: "tool".into(),
                    what: (*what).to_owned(),
                    output: (*out).to_owned(),
                    error: None,
                    ms: 0,
                    path: String::new(),
                    rounds: Vec::new(),
                    running: false,
                    pinned: false,
                })
                .collect(),
            ..crate::workflow::script::empty()
        }
    }

    #[test]
    #[ignore = "asks TypeSafe; set TYPESAFE_API_KEY and run with --ignored --nocapture"]
    fn typesafe_probe_judges_good_and_bad_test_runs() {
        let Some(key) = key() else {
            return println!("TYPESAFE_API_KEY not set; skipped");
        };
        let fetch = (
            "web_fetch {\"url\":\"https://kibrispostasi.com\"}",
            "<page>",
        );
        let list = "1. CTP Gazimağusa'da miting düzenledi\n   Summary: The CTP held a rally in Famagusta, pledging to form a government for everyone.\n   Link: https://www.kibrispostasi.com/c88-GAZIMAGUSA/n621829\n2. Dursun Oğuz: TAKBİS ile tapuda yeni dönem başladı\n   Summary: A new era in land registry began with the TAKBİS system.\n   Link: https://www.kibrispostasi.com/c35-KIBRIS_HABERLERI/n621825\n3. Çorum İskilip'te 5,5 büyüklüğünde deprem\n   Summary: A 5.5 earthquake hit İskilip in Çorum and was felt in Ankara.\n   Link: https://www.kibrispostasi.com/c36-TURKIYE/n621822";
        let more = [
            (
                "Lefkoşa'da su kesintisi yarın sürecek",
                "Water cuts in Nicosia will continue tomorrow while pipes are repaired.",
                "c87-LEFKOSA/n621820",
            ),
            (
                "Akaryakıt fiyatlarında indirim",
                "Fuel prices were cut by up to 2 lira a litre from midnight.",
                "c35-KIBRIS_HABERLERI/n621818",
            ),
            (
                "Girne'de trafik kazası: 2 yaralı",
                "Two people were injured in a car crash on the Kyrenia ring road.",
                "c86-GIRNE/n621815",
            ),
            (
                "Meclis bütçe görüşmelerine başladı",
                "Parliament began debating next year's budget.",
                "c35-KIBRIS_HABERLERI/n621811",
            ),
            (
                "Fırtına uyarısı: kuzey sahillerinde dalga",
                "Forecasters warned of storms and high waves on the north coast.",
                "c35-KIBRIS_HABERLERI/n621808",
            ),
            (
                "Doğu Akdeniz Üniversitesi'ne yeni rektör",
                "Eastern Mediterranean University named a new rector.",
                "c88-GAZIMAGUSA/n621804",
            ),
            (
                "Hellim ihracatı yüzde 12 arttı",
                "Halloumi exports rose 12 percent this year.",
                "c35-KIBRIS_HABERLERI/n621801",
            ),
        ];
        let mut ten = list.to_owned();
        for (i, (title, summary, path)) in more.iter().enumerate() {
            ten.push_str(&format!(
                "\n{}. {title}\n   Summary: {summary}\n   Link: https://www.kibrispostasi.com/{path}",
                i + 4
            ));
        }
        let cases = [
            (
                "good: 10 items with summaries and links",
                true,
                outcome(&ten, &[fetch, ("generate List the 10 newest…", &ten)]),
            ),
            (
                "3 items when about 10 asked",
                false,
                outcome(list, &[fetch, ("generate List the 10 newest…", list)]),
            ),
            (
                "one sentence about the news",
                false,
                outcome(
                    "Cyprus news covers politics, fuel price cuts, crime arrests and storm flooding.",
                    &[fetch, ("generate Summarise…", "")],
                ),
            ),
            (
                "keywords only",
                false,
                outcome(
                    "Political visits health concerns economic shifts social issues crime",
                    &[fetch, ("generate Extract…", "")],
                ),
            ),
            (
                "error text",
                false,
                outcome(
                    "Error: could not fetch https://kibrispostasi.com (timed out)",
                    &[fetch],
                ),
            ),
            (
                "category links, no news",
                false,
                outcome(
                    "https://www.kibrispostasi.com/c86-GIRNE\nhttps://www.kibrispostasi.com/c87-LEFKOSA\nhttps://www.kibrispostasi.com/c88-GAZIMAGUSA",
                    &[fetch],
                ),
            ),
            (
                "only a file written (faked)",
                false,
                outcome(
                    "",
                    &[("write_file {\"path\":\"news.py\"}", make_script::FAKED)],
                ),
            ),
        ];
        let mut wrong = Vec::new();
        for (label, should, o) in &cases {
            let p = crate::typesafe::probabilities(
                &crate::typesafe::Backend::typesafe(crate::typesafe::BASE, &key),
                make_script::judge_state(GOAL, o),
                &make_script::JUDGE_QUESTIONS,
                std::time::Duration::from_secs(60),
            )
            .unwrap();
            let (pass, _, said) = make_script::verdict(&p);
            println!(
                "{} {label}: {said}",
                if pass == *should { "ok  " } else { "MISS" }
            );
            if pass != *should {
                wrong.push(*label);
            }
        }
        assert!(wrong.is_empty(), "judged wrongly: {wrong:?}");
    }
}
