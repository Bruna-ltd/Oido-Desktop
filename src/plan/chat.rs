//! Plans in a chat, behind Settings → "Plan multi-step requests".
//!
//! With it on, and in an agent that has a working folder, each message you send is looked at before
//! the agent answers it, on a worker thread:
//!
//! - **No plan open in the folder.** TypeSafe is asked whether the message takes several steps. If
//!   so, the agent's model writes a plan, it is saved under `.oido/` as a draft and shown in the
//!   chat, and nothing runs until you approve it.
//! - **A plan open** (a draft waiting for your OK, or one that paused). The
//!   [router](super::router) places the message against it. *Continue* approves a draft and goes
//!   on with the steps still pending, one after another, each done by the agent itself as an
//!   unattended task. *Modify* has the model revise the steps not yet done and puts the plan back
//!   to a draft, so what will run is always what you last approved. A change that reaches a step
//!   already done is refused. *Cancel* ends the plan; *skip* ends it and answers the message the
//!   ordinary way ("no plan, just do it"); *clarify* asks which you meant. A small aside or new
//!   work is answered as an ordinary message and the plan stays as it was.
//!
//! Whenever planning cannot help (off, no folder, TypeSafe or the planner failing, a short
//! request, a plan of one step) the message goes the ordinary way, as if this were off. So does
//! every message in a chat a channel carries: a plan is approved, changed or cancelled only here,
//! never by whoever writes from Telegram, Slack or WhatsApp.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::exec::{Outcome, StepRunner, Why, run};
use super::planner::Planner;
use super::router::{self, Handler, Turn};
use super::store::Store;
use super::{Gate, Plan, PlanError, PlanStatus, State, Step, StepSpec, StepStatus};
use crate::app::App;
use crate::delegate::{Crew, Delegated, Note, Taken};
use crate::model::{Message, Outcome as Finish};
use crate::typesafe;

/// How sure TypeSafe must be that a message takes several steps before it is planned. Anything
/// less is answered as an ordinary message, which costs nothing.
const MULTI_STEP: f64 = 0.7;
const TIMEOUT: Duration = Duration::from_secs(30);
/// Asked about what the assistant must do, not about the work the message describes: "file a
/// ticket for <a big feature>" is one action, however many steps the feature has.
const MULTI_STEP_QUESTION: &str = "To handle this message, must the assistant itself carry out several separate actions, each building on the last, rather than a single quick answer or a small change? Recording, filing, ticketing, noting or forwarding a request counts as one action, however large the work it describes.";
/// A message of fewer words than this is never planned, so it costs no TypeSafe request.
const MIN_WORDS: usize = 5;
/// How much of an earlier step's result is handed on to the next.
const HANDED_ON: usize = 600;

/// The shape a plan is asked for in, shared by the first plan and a re-plan.
const STEP_FORMAT: &str = "Reply with only a JSON array and nothing else: no prose, no code fence. Each item is {\"action\": \"what to do, in one or two sentences\", \"side_effect\": true or false}. Set side_effect to true only when the step sends, posts, pays, deletes or deploys something outside this folder; writing or editing files in the folder is false. Add \"who\": \"member name\" to a step that a team member below must do with their tools; leave it out for a step the assistant does itself. If neither the assistant's tools nor the team's can do the request, reply instead with only {\"cannot\": \"what is missing, in one line\"}.";

/// How a step's reply says it could not be done; see [`blocked`].
const BLOCKED: &str = "BLOCKED:";

impl App {
    /// Settings: messages are planned, or are not.
    pub fn set_plan_on(&mut self, on: bool) {
        self.plan_on = on;
        self.save("the planning setting", |db| {
            db.set_setting(crate::persist::PLAN, &on)
        });
    }

    /// Looks at a message before the agent answers it. True when planning took it over, so the
    /// caller does not start a reply: one is started when planning decides it should be answered
    /// the ordinary way.
    pub(crate) fn plan_begin(&mut self, sid: &str, message: &str) -> bool {
        if !self.plan_on
            || message.trim().is_empty()
            || self.busy_in(sid)
            || self.channels.kind_of(sid).is_some()
            || !self.typesafe_connected()
        {
            return false;
        }
        let Some(agent) = self.roster.owner_of(sid) else {
            return false;
        };
        if agent.workdir.as_deref().is_none_or(|w| w.trim().is_empty()) {
            return false;
        }
        let turn = agent
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map_or(0, |s| u32::try_from(s.messages.len()).unwrap_or(u32::MAX));
        let key = self
            .store
            .as_ref()
            .and_then(|db| db.provider_key(crate::providers::TYPESAFE).ok().flatten());
        let (Some(key), Ok(crew)) = (key, self.crew_of(sid)) else {
            return false;
        };
        let team = self.team_of(sid);
        let folder = self.workdir_of(sid);
        let cancel = Arc::new(AtomicBool::new(false));
        self.planning.insert(sid.to_owned(), Arc::clone(&cancel));
        self.plan_live.insert(
            sid.to_owned(),
            Live::new(sid, "Reading your request", &cancel),
        );
        self.beat();
        self.refresh_status_of(sid);
        let (sid, message) = (sid.to_owned(), message.to_owned());
        let stopped = Arc::clone(&cancel);
        let worker_sid = sid.clone();
        self.spawn(
            move || {
                let taken = RefCell::new(Vec::new());
                let ordinary = decide(
                    &Setup {
                        sid: &worker_sid,
                        key: &key,
                        message: &message,
                        turn,
                        crew: &crew,
                        team: &team,
                        cancel: &cancel,
                        taken: &taken,
                    },
                    &Store::open(&folder),
                );
                (taken.into_inner(), ordinary)
            },
            move |app, (taken, ordinary)| {
                for t in taken {
                    app.record_taken(t);
                }
                app.planning.remove(&sid);
                app.plan_live.remove(&sid);
                app.refresh_status_of(&sid);
                // Stopped meanwhile: no reply is started either.
                if ordinary && !stopped.load(Ordering::Relaxed) {
                    app.begin_in(&sid);
                }
            },
        );
        true
    }

    /// Puts a line from the plan in the chat, as the agent's.
    fn plan_say(&mut self, sid: &str, text: String) {
        let Some(chat) = self
            .roster
            .owner_of_mut(sid)
            .and_then(|a| a.sessions.iter_mut().find(|s| s.id == sid))
        else {
            return;
        };
        let message = Message::reply(text, None, Finish::Done);
        let seq = chat.messages.len();
        chat.messages.push(message.clone());
        self.save("the plan", |db| db.put_message(sid, seq, &message));
    }
}

/// What a worker needs to look at one message.
/// What a chat shows while its plan is made or run: the plan as it stands once there is one, what
/// is being done now, and that model call's stages.
pub struct Live {
    pub plan: Option<Plan>,
    /// The step being run, if a step is.
    pub step: Option<u32>,
    pub doing: String,
    pub work: Delegated,
}

impl Live {
    pub(crate) fn new(sid: &str, doing: &str, cancel: &Arc<AtomicBool>) -> Live {
        Live {
            plan: None,
            step: None,
            doing: doing.to_owned(),
            work: Delegated {
                sid: sid.to_owned(),
                member_id: String::new(),
                began: std::time::Instant::now(),
                ended: None,
                text: String::new(),
                stages: Vec::new(),
                input: 0,
                output: 0,
                cancel: Arc::clone(cancel),
            },
        }
    }
}

/// Changes chat `sid`'s [`Live`], on the UI thread, if the plan is still on.
fn live(sid: &str, f: impl FnOnce(&mut Live) + Send + 'static) {
    let sid = sid.to_owned();
    crate::app::on_ui_thread(move |app| {
        if let Some(l) = app.plan_live.get_mut(&sid) {
            f(l);
        }
    });
}

/// A new piece of work starts in chat `sid`: `step` (none while planning), described as `doing`.
fn doing(sid: &str, step: Option<u32>, doing: String) {
    live(sid, move |l| {
        let cancel = Arc::clone(&l.work.cancel);
        let plan = l.plan.take();
        *l = Live::new(&l.work.sid, &doing, &cancel);
        (l.plan, l.step) = (plan, step);
    });
}

/// Passes what a worker says on to chat `sid`'s live stages.
fn teller(sid: &str) -> impl Fn(Note) + use<> {
    let sid = sid.to_owned();
    move |note| live(&sid, move |l| l.work.hear(note))
}

struct Setup<'a> {
    sid: &'a str,
    key: &'a str,
    message: &'a str,
    turn: u32,
    crew: &'a Crew,
    /// The agent's team, who may each be handed a step.
    team: &'a [Crew],
    cancel: &'a Arc<AtomicBool>,
    /// Every task done for the plan, to be filed as runs on the UI thread.
    taken: &'a RefCell<Vec<Taken>>,
}

fn say(sid: &str, text: String) {
    let sid = sid.to_owned();
    crate::app::on_ui_thread(move |app| app.plan_say(&sid, text));
}

fn warn(what: &str, why: impl std::fmt::Display) {
    eprintln!("oido: plans: {what}: {why}");
}

/// Places the message and does what that calls for. True when the message should now be answered
/// the ordinary way.
fn decide(s: &Setup, store: &Store) -> bool {
    let mut state = match store.state() {
        Ok(state) => state,
        Err(e) => {
            warn("could not read .oido", e);
            return true;
        }
    };
    let open = state
        .active_plan_id
        .as_deref()
        .and_then(|id| match store.plan(id) {
            Ok(plan) => plan,
            Err(e) => {
                warn("could not read the open plan", e);
                None
            }
        })
        .filter(|p| matches!(p.status, PlanStatus::Active | PlanStatus::Draft));
    if let Some(mut plan) = open {
        let turn = Turn {
            text: s.message,
            plan: &plan,
            parked: &[],
        };
        return match router::classify(typesafe::BASE, s.key, &turn) {
            Err(e) => {
                warn("the router failed", e);
                true
            }
            Ok(Handler::Continue) => {
                plan.status = PlanStatus::Active;
                go(s, store, &mut state, &mut plan);
                false
            }
            Ok(Handler::Modify) => {
                revise(s, store, &mut plan);
                false
            }
            Ok(Handler::Conflict) => {
                say(
                    s.sid,
                    "That would change a step that is already done, and I will not redo or rewrite a done step. Tell me what to do instead: add a new step after it, or cancel the plan.".to_owned(),
                );
                false
            }
            Ok(Handler::Cancel) => {
                plan.status = PlanStatus::Aborted;
                end(store, &mut state, &plan);
                say(
                    s.sid,
                    format!(
                        "Plan stopped: {}\n\nSteps already done stay done.",
                        plan.goal
                    ),
                );
                false
            }
            Ok(Handler::Clarify) => {
                let waiting = plan.status == PlanStatus::Draft;
                say(
                    s.sid,
                    format!(
                        "There is a plan open (\"{}\"){}. Do you want to {} it, change it, or cancel it?",
                        plan.goal,
                        if waiting { ", waiting for your OK" } else { "" },
                        if waiting { "approve" } else { "carry on with" },
                    ),
                );
                false
            }
            // No plan wanted: drop it and do what was asked the ordinary way.
            Ok(Handler::Skip) => {
                plan.status = PlanStatus::Aborted;
                end(store, &mut state, &plan);
                true
            }
            // An aside, a sub-plan, new work: answered as an ordinary message, plan untouched.
            Ok(_) => true,
        };
    }
    if too_short(s.message) {
        return true;
    }
    match typesafe::probability(
        &typesafe::Backend::typesafe(typesafe::BASE, s.key),
        s.message,
        MULTI_STEP_QUESTION,
        TIMEOUT,
    ) {
        Ok(p) if p >= MULTI_STEP => {}
        Ok(_) => return true,
        Err(e) => {
            warn("could not tell if the request needs a plan", e);
            return true;
        }
    }
    let asker = s.crew.without_tools();
    let kit = kit_of(s.crew, s.team);
    let planner = ModelPlanner {
        sid: s.sid,
        crew: &asker,
        kit: &kit,
        cancel: s.cancel,
        taken: s.taken,
    };
    let mut plan = match Gate::default().plan(&planner, s.message, s.turn) {
        Ok(plan) => plan,
        Err(PlanError::Cannot(why)) => {
            say(s.sid, cannot(&why));
            return false;
        }
        Err(e) => {
            warn("no plan", e);
            return true;
        }
    };
    // One step is no plan: the ordinary run does it, with its usual approvals.
    if plan.steps.len() < 2 {
        return true;
    }
    plan.status = PlanStatus::Draft;
    state.active_plan_id = Some(plan.id.clone());
    if let Err(e) = store
        .save_plan(&plan)
        .and_then(|()| store.save_state(&state))
    {
        warn("could not save the plan", e);
        return true;
    }
    say(s.sid, proposal(&plan));
    false
}

/// The model rewrites the steps not yet done as the person asked. The plan goes back to a draft,
/// so what runs next is always what they last approved.
fn revise(s: &Setup, store: &Store, plan: &mut Plan) {
    let asker = s.crew.without_tools();
    let kit = kit_of(s.crew, s.team);
    let planner = ModelPlanner {
        sid: s.sid,
        crew: &asker,
        kit: &kit,
        cancel: s.cancel,
        taken: s.taken,
    };
    let revised = planner
        .revise(plan, s.message)
        .and_then(|specs| plan.replace_pending(specs));
    if let Err(e) = revised {
        say(
            s.sid,
            format!(
                "I could not change the plan: {e}. It is as it was; say what you want changed, or approve it."
            ),
        );
        return;
    }
    plan.status = PlanStatus::Draft;
    if let Err(e) = store.save_plan(plan) {
        warn("could not save the plan", e);
    }
    say(s.sid, proposal(plan));
}

/// The plan as the person is asked to approve it.
fn proposal(plan: &Plan) -> String {
    let outside = plan.steps.iter().any(|st| st.side_effect);
    format!(
        "**Plan** — nothing has run yet.\n\n{}\n\n{}Reply **go** to run it, tell me what to change, or **cancel**.",
        listing(plan),
        if outside {
            "⚠ marks a step that changes something outside this folder.\n\n"
        } else {
            ""
        },
    )
}

/// Runs what is pending of `plan`, saving it and telling the chat as each step ends.
fn go(s: &Setup, store: &Store, state: &mut State, plan: &mut Plan) {
    let asker = s.crew.without_tools();
    let kit = kit_of(s.crew, s.team);
    let planner = ModelPlanner {
        sid: s.sid,
        crew: &asker,
        kit: &kit,
        cancel: s.cancel,
        taken: s.taken,
    };
    let runner = ModelRunner {
        sid: s.sid,
        crew: s.crew,
        team: s.team,
        cancel: s.cancel,
        taken: s.taken,
        goal: plan.goal.clone(),
        done: RefCell::new(
            plan.steps
                .iter()
                .filter(|st| st.status == StepStatus::Done)
                .map(|st| (st.action.clone(), st.result.clone().unwrap_or_default()))
                .collect(),
        ),
    };
    let told: RefCell<HashSet<u32>> = RefCell::new(
        plan.steps
            .iter()
            .filter(|st| st.status != StepStatus::Pending)
            .map(|st| st.id)
            .collect(),
    );
    let replans = Cell::new(plan.replans);
    let shown = plan.clone();
    live(s.sid, move |l| l.plan = Some(shown));
    let outcome = run(plan, &runner, &planner, s.cancel, &mut |p| {
        let shown = p.clone();
        live(s.sid, move |l| l.plan = Some(shown));
        if let Err(e) = store.save_plan(p) {
            warn("could not save the plan", e);
        }
        progress(s.sid, p, &mut told.borrow_mut(), &replans);
    });
    match outcome {
        Outcome::Done => {
            end(store, state, plan);
            let last = plan
                .steps
                .iter()
                .rev()
                .find(|st| st.status == StepStatus::Done)
                .and_then(|st| st.result.as_deref())
                .unwrap_or_default();
            say(s.sid, format!("**Plan finished.**\n\n{last}"));
        }
        Outcome::Failed { step, error, why } => {
            end(store, state, plan);
            say(s.sid, failure(step, &error, &why));
        }
        Outcome::Stopped => say(
            s.sid,
            "Plan paused. Tell me to carry on and it goes on with the steps left.".to_owned(),
        ),
        Outcome::NotActive => {}
    }
}

/// Tells the chat about steps that have ended since last time, and a changed plan.
fn progress(sid: &str, plan: &Plan, told: &mut HashSet<u32>, replans: &Cell<u32>) {
    for st in &plan.steps {
        if st.status == StepStatus::Pending || !told.insert(st.id) {
            continue;
        }
        let mark = if st.status == StepStatus::Done {
            "✓"
        } else {
            "✗"
        };
        say(sid, format!("{mark} Step {}: {}", st.id, named(st)));
    }
    if plan.replans != replans.replace(plan.replans) && plan.status == super::PlanStatus::Active {
        say(
            sid,
            format!("**Plan changed** after a step failed:\n\n{}", listing(plan)),
        );
    }
}

/// The plan is over: nothing is open in the folder any more.
fn end(store: &Store, state: &mut State, plan: &Plan) {
    state.active_plan_id = None;
    if let Err(e) = store.save_plan(plan).and_then(|()| store.save_state(state)) {
        warn("could not close the plan", e);
    }
}

fn listing(plan: &Plan) -> String {
    plan.steps
        .iter()
        .map(|s| {
            let done = if s.status == StepStatus::Done {
                " ✓"
            } else {
                ""
            };
            let outside = if s.side_effect { "⚠ " } else { "" };
            format!("{}. {outside}{}{done}", s.id, named(s))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A step's action, with who does it when that is a team member.
fn named(step: &Step) -> String {
    match &step.who {
        Some(who) => format!("{} ({who})", step.action),
        None => step.action.clone(),
    }
}

fn cannot(why: &str) -> String {
    format!(
        "**No plan.** Neither this agent nor its team has the tools for it: {why}\n\nGive the agent or a team member the tools it needs in their settings, then ask again."
    )
}

fn failure(step: u32, error: &str, why: &Why) -> String {
    let because = match why {
        Why::CapReached => "the plan had already been changed twice".to_owned(),
        Why::SideEffect => "it changes something outside this folder and may have partly happened, so I did not retry or plan around it".to_owned(),
        Why::Replan(e) => format!("the plan could not be changed: {e}"),
    };
    format!("**Plan stopped.** Step {step} failed: {error}\n\nI did not go on because {because}.")
}

fn brief(text: &str, most: usize) -> String {
    let mut out: String = text.chars().take(most).collect();
    if text.chars().count() > most {
        out.push('…');
    }
    out
}

/// Steps from the model's reply: the first JSON array in it.
fn parse_steps(reply: &str) -> Result<Vec<StepSpec>, PlanError> {
    let not_a_list = || PlanError::Planner("the reply was not a JSON list of steps".into());
    // `{"cannot": ...}` before any list is a refusal, not a malformed plan.
    let list_at = reply.find('[');
    if let (Some(from), Some(to)) = (reply.find('{'), reply.rfind('}'))
        && list_at.is_none_or(|l| from < l)
        && from < to
        && let Ok(Refusal { cannot }) = serde_json::from_str(&reply[from..=to])
    {
        return Err(PlanError::Cannot(cannot));
    }
    let (Some(from), Some(to)) = (list_at, reply.rfind(']')) else {
        return Err(not_a_list());
    };
    if to < from {
        return Err(not_a_list());
    }
    serde_json::from_str(&reply[from..=to]).map_err(|_| not_a_list())
}

/// Too short to be worth asking whether it needs a plan.
fn too_short(message: &str) -> bool {
    message.split_whitespace().count() < MIN_WORDS
}

#[derive(serde::Deserialize)]
struct Refusal {
    cannot: String,
}

/// What the steps will be done with: the agent's tools and each team member's, so a plan uses
/// them by name, hands a step to whoever has the tools for it, and asks for nothing else.
fn kit_of(crew: &Crew, team: &[Crew]) -> String {
    let team: Vec<(&str, String)> = team.iter().map(|m| (m.name(), m.tool_list())).collect();
    kit(&crew.tool_list(), &team)
}

fn kit(tools: &str, team: &[(&str, String)]) -> String {
    let mut out = if tools.is_empty() {
        "The assistant has no tools.\n".to_owned()
    } else {
        format!("The assistant has only these tools:\n{tools}")
    };
    if !team.is_empty() {
        out.push_str("\nIts team, who can each be handed a step, with only these tools:\n");
        for (name, tools) in team {
            let tools = if tools.is_empty() {
                "(no tools)\n"
            } else {
                tools
            };
            out.push_str(&format!("{name}:\n{tools}"));
        }
    }
    out
}

fn plan_prompt(request: &str, kit: &str) -> String {
    format!(
        "You are planning, not doing. Break this request into 1 to 8 concrete steps, to be done in order by an assistant with no one to ask. If one action does it (one tool call, one reply, filing or noting something), give exactly one step; do not pad. Each step should say which tool it uses and what counts as done.\n\n{kit}\n{STEP_FORMAT}\n\nRequest: {request}"
    )
}

fn replan_prompt(plan: &Plan, failed: &Step, kit: &str) -> String {
    let done: String = plan
        .steps
        .iter()
        .filter(|s| s.status == StepStatus::Done)
        .map(|s| {
            format!(
                "- {}: {}\n",
                s.action,
                brief(s.result.as_deref().unwrap_or_default(), HANDED_ON)
            )
        })
        .collect();
    format!(
        "A plan is part way through and a step failed. You are planning, not doing.\n\n{}\nRequest: {}\n\nDone so far:\n{}\nFailed step: {}\nWhy it failed: {}\n\nGive the steps still needed to finish the request, replacing every step not yet done. Do not repeat what is done.\n{STEP_FORMAT}",
        kit,
        plan.goal,
        if done.is_empty() {
            "nothing yet\n"
        } else {
            &done
        },
        failed.action,
        brief(failed.result.as_deref().unwrap_or_default(), HANDED_ON),
    )
}

fn revise_prompt(plan: &Plan, change: &str, kit: &str) -> String {
    let current: String = plan
        .steps
        .iter()
        .map(|s| {
            let done = if s.status == StepStatus::Done {
                " (done)"
            } else {
                ""
            };
            format!("{}. {}{done}\n", s.id, s.action)
        })
        .collect();
    format!(
        "You are revising a plan, not doing it.\n\n{}\nRequest: {}\n\nCurrent plan:\n{current}\nThe person asks for this change: {change}\n\nGive the steps still to do, replacing every step not yet done: keep what should stay, and change, add or drop the rest as asked. Do not repeat steps already done.\n{STEP_FORMAT}",
        kit, plan.goal,
    )
}

fn step_prompt(goal: &str, done: &[(String, String)], action: &str) -> String {
    let before: String = done
        .iter()
        .map(|(a, r)| format!("- {a}: {}\n", brief(r, HANDED_ON)))
        .collect();
    format!(
        "You are doing one step of a larger job, with no one to ask.\n\nJob: {goal}\n\nDone so far:\n{}\nDo this step now, then reply with what you did and anything the later steps need to know. If you could not do it, make the first line of your reply {BLOCKED} and why, in one line.\n\nThe step:\n{action}",
        if before.is_empty() {
            "nothing yet\n"
        } else {
            &before
        },
    )
}

/// The agent's model, asked for steps with no tools in hand.
struct ModelPlanner<'a> {
    sid: &'a str,
    crew: &'a Crew,
    /// What the steps run with, from [`kit_of`].
    kit: &'a str,
    cancel: &'a Arc<AtomicBool>,
    taken: &'a RefCell<Vec<Taken>>,
}

impl ModelPlanner<'_> {
    fn ask(&self, task: &str, what: &str) -> Result<Vec<StepSpec>, PlanError> {
        doing(self.sid, None, what.to_owned());
        let taken = self
            .crew
            .take_telling(task, None, self.cancel, &teller(self.sid));
        let reply = taken.answer();
        self.taken.borrow_mut().push(taken);
        parse_steps(&reply.map_err(PlanError::Planner)?)
    }
}

impl Planner for ModelPlanner<'_> {
    fn plan(&self, request: &str) -> Result<Vec<StepSpec>, PlanError> {
        self.ask(&plan_prompt(request, self.kit), "Making a plan")
    }

    fn replan(&self, plan: &Plan, failed: &Step) -> Result<Vec<StepSpec>, PlanError> {
        self.ask(
            &replan_prompt(plan, failed, self.kit),
            "A step failed: changing the plan",
        )
    }

    fn revise(&self, plan: &Plan, change: &str) -> Result<Vec<StepSpec>, PlanError> {
        self.ask(&revise_prompt(plan, change, self.kit), "Changing the plan")
    }
}

/// Each step done by the agent itself, as a task of its own, with what came before in hand.
/// Why a step's reply says it could not be done, when its first line starts [`BLOCKED`]. Markdown
/// bold around the word is allowed, since models add it.
fn blocked(reply: &str) -> Option<String> {
    let first = reply.trim_start().lines().next()?;
    let bare = first.trim_start_matches(['*', '_', ' ']);
    let head = bare.get(..BLOCKED.len())?;
    if !head.eq_ignore_ascii_case(BLOCKED) {
        return None;
    }
    let why = bare[BLOCKED.len()..].trim_matches(['*', '_', ' ']);
    Some(if why.is_empty() { first.trim() } else { why }.to_owned())
}

struct ModelRunner<'a> {
    sid: &'a str,
    crew: &'a Crew,
    team: &'a [Crew],
    cancel: &'a Arc<AtomicBool>,
    taken: &'a RefCell<Vec<Taken>>,
    goal: String,
    /// (action, result) of each step done so far.
    done: RefCell<Vec<(String, String)>>,
}

impl StepRunner for ModelRunner<'_> {
    fn run(&self, step: &Step) -> Result<String, String> {
        let crew = match &step.who {
            None => self.crew,
            Some(who) => self
                .team
                .iter()
                .find(|m| m.is(who))
                .ok_or_else(|| format!("no one on the team is called {who:?}"))?,
        };
        let task = step_prompt(&self.goal, &self.done.borrow(), &step.action);
        doing(
            self.sid,
            Some(step.id),
            format!("Step {}: {}", step.id, named(step)),
        );
        let taken = crew.take_telling(&task, None, self.cancel, &teller(self.sid));
        let answer = taken.answer().and_then(|text| match blocked(&text) {
            Some(why) => Err(why),
            None => Ok(text),
        });
        self.taken.borrow_mut().push(taken);
        if let Ok(text) = &answer {
            self.done
                .borrow_mut()
                .push((step.action.clone(), text.clone()));
        }
        answer
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::spec;
    use super::*;

    #[test]
    fn the_first_json_array_in_a_reply_is_the_plan() {
        let reply = "Here you go:\n```json\n[{\"action\":\"write the page\",\"side_effect\":false},{\"action\":\"deploy\",\"side_effect\":true}]\n```";
        let steps = parse_steps(reply).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].action, "write the page");
        assert!(!steps[0].side_effect && steps[1].side_effect);
    }

    #[test]
    fn a_reply_that_is_not_a_list_of_steps_is_an_error() {
        for reply in ["", "no list here", "] [", "[1, 2]", "[{\"nope\": 1}]"] {
            assert!(parse_steps(reply).is_err(), "{reply:?} was accepted");
        }
    }

    #[test]
    fn a_step_carries_the_goal_and_what_came_before() {
        let done = [("make the folder".to_owned(), "made it".to_owned())];
        let p = step_prompt("a bakery site", &done, "write index.html");
        assert!(p.contains("a bakery site") && p.contains("make the folder: made it"));
        assert!(p.ends_with("The step:\nwrite index.html"));
        assert!(step_prompt("g", &[], "a").contains("nothing yet"));
    }

    #[test]
    fn a_replan_names_what_is_done_and_what_failed_and_forbids_repeats() {
        let mut plan = Plan::new("g", vec![spec("a", false), spec("b", false)], 0).unwrap();
        plan.steps[0].status = StepStatus::Done;
        plan.steps[0].result = Some("did a".into());
        plan.steps[1].status = StepStatus::Failed;
        plan.steps[1].result = Some("b broke".into());
        let p = replan_prompt(
            &plan,
            &plan.steps[1].clone(),
            &kit("- shell: run a command\n", &[]),
        );
        assert!(p.contains("a: did a") && p.contains("Failed step: b"));
        assert!(p.contains("b broke") && p.contains("Do not repeat"));
        assert!(p.contains("only these tools:\n- shell: run a command"));
    }

    #[test]
    fn a_plan_is_made_with_the_tools_at_hand_or_refused() {
        let team = [("Mail", "- gmail_search: find mail\n".to_owned())];
        let p = plan_prompt("book a slot", &kit("- shell: run a command\n", &team));
        assert!(p.contains("only these tools:\n- shell: run a command"));
        assert!(p.contains("Its team") && p.contains("Mail:\n- gmail_search: find mail"));
        assert!(p.contains("\"cannot\"") && p.contains("\"who\""));
        assert!(kit("", &[]).contains("has no tools") && !kit("", &[]).contains("team"));
        let list = "[{\"action\": \"find it\", \"side_effect\": false, \"who\": \"Mail\"}]";
        assert_eq!(parse_steps(list).unwrap()[0].who.as_deref(), Some("Mail"));
        let refusal = "Sorry.\n{\"cannot\": \"no mail or calendar tool\"}";
        assert_eq!(
            parse_steps(refusal),
            Err(PlanError::Cannot("no mail or calendar tool".into()))
        );
        // A list wins over an object inside it.
        let list = "[{\"action\": \"a\", \"side_effect\": false}]";
        assert_eq!(parse_steps(list).unwrap().len(), 1);
    }

    #[test]
    fn a_step_that_says_blocked_failed() {
        assert_eq!(
            blocked("BLOCKED: no calendar tool\nmore").as_deref(),
            Some("no calendar tool")
        );
        assert_eq!(
            blocked("  **Blocked:** no mail").as_deref(),
            Some("no mail")
        );
        assert_eq!(blocked("BLOCKED:").as_deref(), Some("BLOCKED:"));
        for fine in ["Did it.", "", "Not blocked: all good", "BLOCK"] {
            assert_eq!(blocked(fine), None, "{fine:?}");
        }
        assert!(step_prompt("g", &[], "a").contains(BLOCKED));
    }

    #[test]
    fn a_proposal_marks_outside_steps_and_asks_for_approval() {
        let plan = Plan::new("g", vec![spec("write", false), spec("deploy", true)], 0).unwrap();
        let p = proposal(&plan);
        assert!(p.contains("nothing has run yet") && p.contains("2. ⚠ deploy"));
        assert!(p.contains("**go**") && p.contains("outside this folder"));
        let quiet = Plan::new("g", vec![spec("write", false)], 0).unwrap();
        assert!(!proposal(&quiet).contains("outside this folder"));
    }

    #[test]
    fn a_revision_names_the_change_and_marks_done_steps() {
        let mut plan = Plan::new("g", vec![spec("a", false), spec("deploy", true)], 0).unwrap();
        plan.steps[0].status = StepStatus::Done;
        let p = revise_prompt(&plan, "drop the deploy", &kit("", &[]));
        assert!(p.contains("1. a (done)") && p.contains("2. deploy\n"));
        assert!(p.contains("drop the deploy") && p.contains("Do not repeat"));
    }

    #[test]
    fn long_results_are_cut_when_handed_on() {
        assert_eq!(brief("abcdef", 3), "abc…");
        assert_eq!(brief("abc", 3), "abc");
    }

    #[test]
    fn short_messages_are_never_asked_about() {
        assert!(too_short("go"));
        assert!(too_short("add it to clickup"));
        assert!(!too_short(
            "research the channel tools and then write the docs"
        ));
    }

    #[test]
    fn the_planner_may_answer_with_one_step() {
        let prompt = plan_prompt("file a ticket", "");
        assert!(prompt.contains("1 to 8") && prompt.contains("exactly one step"));
    }

    #[test]
    fn planning_stays_out_of_the_way_unless_it_can_work() {
        let db = crate::testing::TempDb::new();
        let (mut app, _seen) = crate::testing::app_with_server(&db, vec![]);
        let sid = app.roster.current().unwrap().chat().id.clone();
        app.roster.current_mut().unwrap().workdir = Some("/tmp".into());
        // Off: nothing is taken over.
        assert!(!app.plan_begin(&sid, "build me a website"));
        // On, but TypeSafe is not connected: still nothing.
        app.plan_on = true;
        assert!(!app.plan_begin(&sid, "build me a website"));
        // A chat a channel carries is never planned, so no plan waits on a channel's OK.
        app.channels
            .get_mut(crate::channels::Kind::Telegram)
            .chats
            .push(crate::channels::Binding {
                user: "u".into(),
                agent: app.roster.current().unwrap().id.clone(),
                session: sid.clone(),
            });
        assert!(!app.plan_begin(&sid, "build me a website"));
        assert!(app.planning.is_empty());
    }
}
