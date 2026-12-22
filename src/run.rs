//! Running an agent: a message you send starts a run. The agent's brief and the chat since the
//! last "Start fresh" go to the agent's model, and the reply is written into the chat as it
//! streams in. When the model calls tools and is asked again with what they gave back, that is the
//! same run. Every run is recorded (see [`crate::runs`]) as it goes, however it ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::app::{App, Effort, Route};
use crate::completion::{
    self, Call, Completion, Endpoint, Error, Event, Request, Role, Think, Tokens, Turn,
};
use crate::credentials::Credential;
use crate::model::{AgentStatus, Message, Outcome, Session, Stats, ToolCall, new_id};
use crate::models::ModelRef;
use crate::providers::ModelStatus;
use crate::runs::{Reply, Run, Setup, Status, Trace};

/// How often streamed text reaches the screen: often enough to read as typing, rarely enough that
/// a fast model does not redraw on every token.
const FLUSH: Duration = Duration::from_millis(40);
/// Chats are named after their first message, up to this many characters.
const TITLE: usize = 40;

/// The most of a reply's thinking the chat keeps, in bytes: past it, an ellipsis shows where it
/// stopped. A model can think at great length, and the chat saves it with the reply.
const THINKING_LIMIT: usize = 64 * 1024;

/// A reply being written: one model call of a run, and what its step needs when it ends.
pub struct Live {
    run_id: String,
    agent_id: String,
    model: ModelRef,
    cancel: Arc<AtomicBool>,
    began: Instant,
    /// The messages the model was sent, as readable text.
    sent: String,
    reasoning: String,
    /// How long it thought: until its first word, when it thought out loud.
    thought: Option<Duration>,
    /// How long until the first of the reply (a word, a thought, a tool call) arrived.
    first: Option<Duration>,
    tokens: Tokens,
    /// What was sent, before the guard hid its secrets: kept so a call refused as too long can go
    /// again, trimmed.
    request: Option<Request>,
    /// The secrets hidden from the model in this call, to put back in what it writes.
    hidden: crate::guard::Hidden,
    /// The tokens, estimated, trimmed from what was sent.
    trimmed: u32,
    /// Whether this is that second go, which trims all it can.
    retried: bool,
}

/// A job running for one of a chat's tool calls, which the chat waits for. Stop ends the wait at
/// once, whether or not the job can be interrupted: a job that comes back later finds its call
/// answered already, and is ignored.
pub struct Running {
    /// The call it answers.
    pub call: String,
    /// Asks the job to end; it ends by itself soon after, or at its time limit.
    pub cancel: Arc<AtomicBool>,
    /// What it is doing now, in a line, for a job that goes through stages (`make_script`).
    pub stage: Option<String>,
}

/// What a job's call is answered with when you stop it before it came back.
const STOPPED_TOLD: &str = "The person stopped this before it finished.";

/// The messages the model sees: everything since the last divider that was answered in full, with
/// the tools it called and what came back. After a summary, the summary goes first, then the
/// messages it kept, then what came after it. Replies that were stopped or failed are left out, so
/// two messages of yours in a row become one. Calls with no id are sample data and are not sent.
pub fn build_turns(messages: &[Message]) -> Vec<Turn> {
    let last = messages
        .iter()
        .rposition(|m| matches!(m, Message::Divider(_) | Message::Summary { .. }));
    let mut turns: Vec<Turn> = Vec::new();
    let sent: Vec<&Message> = match last.map(|i| (i, &messages[i])) {
        Some((i, Message::Summary { text, keeps, .. })) => {
            turns.push(Turn::user(crate::window::summary_turn(text)));
            messages[i.saturating_sub(*keeps)..i]
                .iter()
                .chain(&messages[i + 1..])
                .collect()
        }
        Some((i, _)) => messages[i + 1..].iter().collect(),
        None => messages.iter().collect(),
    };
    for m in sent {
        match m {
            Message::User(p) => {
                let text = p.for_model();
                let images = p.images().map(|i| crate::completion::Image {
                    media_type: i.media_type.clone(),
                    data: i.data.clone(),
                });
                match turns.last_mut().filter(|l| l.role == Role::User) {
                    Some(last) => {
                        if !text.is_empty() {
                            if !last.text.is_empty() {
                                last.text.push_str("\n\n");
                            }
                            last.text.push_str(&text);
                        }
                        last.images.extend(images);
                    }
                    None => turns.push(Turn::user_with(text, images.collect())),
                }
            }
            Message::Assistant {
                text,
                tools,
                outcome: Outcome::Done,
                ..
            } => {
                let called: Vec<&ToolCall> = tools.iter().filter(|t| !t.id.is_empty()).collect();
                // A chat cannot start with the assistant.
                if turns.is_empty() || (text.is_empty() && called.is_empty()) {
                    continue;
                }
                let calls = called
                    .iter()
                    .map(|t| Call {
                        id: t.id.clone(),
                        name: t.name.clone(),
                        args: t.args.clone(),
                    })
                    .collect();
                turns.push(Turn::assistant(text.clone(), calls));
                for t in called {
                    let result = t.output.clone().unwrap_or_else(|| "(no answer)".to_owned());
                    turns.push(Turn::tool(t.id.clone(), result));
                }
            }
            _ => {}
        }
    }
    turns
}

/// The messages sent, as text for the run's record. The brief, skills, context and tools go with
/// every call too; the run records them once, as its first steps.
pub(crate) fn transcript(turns: &[Turn]) -> String {
    let mut parts = Vec::new();
    for t in turns {
        let who = match t.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool result",
        };
        parts.push(format!("[{who}]\n{}", t.text));
        // A picture's bytes stay out of the record; that it was sent does not.
        match t.images.len() {
            0 => {}
            1 => parts.push("[1 picture]".to_owned()),
            n => parts.push(format!("[{n} pictures]")),
        }
        for c in &t.calls {
            parts.push(format!("[tool call] {} {}", c.name, c.args));
        }
    }
    parts.join("\n\n")
}

fn title_of(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    let mut title: String = line.chars().take(TITLE).collect();
    if line.chars().count() > TITLE {
        title.push('…');
    }
    title
}

pub(crate) fn think_of(effort: Effort) -> Option<Think> {
    match effort {
        Effort::Off => None,
        Effort::Low => Some(Think::Low),
        Effort::Medium => Some(Think::Medium),
        Effort::High => Some(Think::High),
    }
}

impl Live {
    fn new(run_id: &str, agent_id: &str, model: ModelRef) -> Live {
        Live {
            run_id: run_id.to_owned(),
            agent_id: agent_id.to_owned(),
            model,
            cancel: Arc::new(AtomicBool::new(false)),
            began: Instant::now(),
            sent: String::new(),
            reasoning: String::new(),
            thought: None,
            first: None,
            tokens: Tokens::default(),
            request: None,
            hidden: crate::guard::Hidden::default(),
            trimmed: 0,
            retried: false,
        }
    }

    /// A reply in progress, for screenshots.
    #[cfg(debug_assertions)]
    pub fn demo() -> Live {
        Live::new("r1", "", ModelRef::new("openai", "x"))
    }
}

impl App {
    /// Whether agent `agent_id` has work going in any of its chats: a reply or summary being
    /// written, a job (a command, a fetch, a workflow...) or a task handed to the team that has
    /// not come back.
    pub(crate) fn working(&self, agent_id: &str) -> bool {
        self.roster
            .agent_ref(agent_id)
            .is_some_and(|a| a.sessions.iter().any(|s| self.busy_in(&s.id)))
    }

    /// Shows what the agent is doing: working while it has work, else idle. Waiting for your
    /// go-ahead stays until that is settled. Call it wherever work may have ended or begun.
    pub(crate) fn refresh_status(&mut self, agent_id: &str) {
        let working = self.working(agent_id);
        if let Some(a) = self
            .roster
            .agent_mut(agent_id)
            .filter(|a| a.status != AgentStatus::Waiting)
        {
            a.status = if working {
                AgentStatus::Running
            } else {
                AgentStatus::Idle
            };
        }
    }

    /// [`App::refresh_status`] for the agent that owns chat `sid`.
    pub(crate) fn refresh_status_of(&mut self, sid: &str) {
        if let Some(id) = self.roster.owner_of(sid).map(|a| a.id.clone()) {
            self.refresh_status(&id);
        }
    }

    /// How many background processes agent `a` has running, in all its chats.
    pub fn background_running(&self, a: &crate::agents::Agent) -> usize {
        a.sessions
            .iter()
            .map(|s| self.processes.running_in(&s.id))
            .sum()
    }

    /// The commands agent `a` has running in the background, in all its chats.
    pub fn background_commands(&self, a: &crate::agents::Agent) -> Vec<String> {
        a.sessions
            .iter()
            .flat_map(|s| self.processes.running_commands(&s.id))
            .collect()
    }

    /// Ends every background process agent `a` has, in all its chats.
    pub fn stop_background(&mut self, agent: &str) {
        let Some(a) = self.roster.list.iter().find(|a| a.id == agent) else {
            return;
        };
        for s in &a.sessions {
            self.processes.stop_chat(&s.id);
        }
    }

    /// Seconds the open chat's reply has been in progress.
    pub fn writing_secs(&self) -> Option<u64> {
        let id = &self.current()?.chat().id;
        self.live.get(id).map(|l| l.began.elapsed().as_secs())
    }

    /// Whether the open chat is waiting for a reply.
    pub fn busy(&self) -> bool {
        self.current().is_some_and(|a| self.busy_in(&a.chat().id))
    }

    /// Whether chat `sid` is waiting for a reply, a command or a team member.
    pub(crate) fn busy_in(&self, sid: &str) -> bool {
        self.live.contains_key(sid)
            || self.commands.contains_key(sid)
            || self.delegating.contains_key(sid)
            || self.summarizing.contains_key(sid)
            || self.routing.contains(sid)
            || self.planning.contains_key(sid)
            || self.hooking.contains_key(sid)
    }

    /// Puts your message in chat `sid`, which need not be the open one, and starts the reply.
    pub(crate) fn post(&mut self, sid: &str, prompt: crate::prompt::Prompt) {
        let Some(agent) = self.roster.owner_of_mut(sid) else {
            return;
        };
        let agent_id = agent.id.clone();
        let Some(position) = agent.sessions.iter().position(|s| s.id == sid) else {
            return;
        };
        let text = prompt.text.clone();
        let chat = &mut agent.sessions[position];
        let naming = chat.title == "New chat" && chat.messages.is_empty();
        if naming {
            chat.title = match prompt.text.trim() {
                "" => title_of(prompt.attachments.first().map_or("", |a| a.name())),
                text => title_of(text),
            };
        }
        let message = Message::User(prompt);
        let seq = chat.messages.len();
        // Only the chat's row is saved with its new name, so its messages need not come along.
        let named = naming.then(|| Session {
            id: chat.id.clone(),
            title: chat.title.clone(),
            messages: Vec::new(),
        });
        chat.messages.push(message.clone());
        self.save("the message", |db| db.put_message(sid, seq, &message));
        if let Some(named) = named {
            self.save("the chat", |db| {
                db.save_session(&agent_id, &named, position)
            });
        }
        self.fire(
            sid,
            crate::hooks::Event::BeforeAgent,
            serde_json::json!({"message": text}),
        );
        self.begin_fresh(sid, &text);
    }

    /// Starts the reply to a new message. With sorting on, TypeSafe reads the message first and
    /// the run starts when it has: as a list-and-judge task, or as any other. Without it, or when
    /// TypeSafe cannot be asked, the run starts at once as it always did.
    fn begin_fresh(&mut self, sid: &str, message: &str) {
        self.bulk.remove(sid);
        if self.plan_begin(sid, message) {
            return;
        }
        let key = (self.route_bulk && self.typesafe_connected())
            .then(|| {
                let db = self.store.as_ref()?;
                db.provider_key(crate::providers::TYPESAFE).ok().flatten()
            })
            .flatten()
            .filter(|_| !message.trim().is_empty() && !self.busy_in(sid));
        let Some(key) = key else {
            self.begin_in(sid);
            return;
        };
        self.routing.insert(sid.to_owned());
        self.refresh_status_of(sid);
        let (sid, message) = (sid.to_owned(), message.to_owned());
        self.spawn(
            move || crate::delegate::is_bulk(crate::typesafe::BASE, &key, &message),
            move |app, bulk| {
                // Stopped meanwhile: the run does not start.
                if !app.routing.remove(&sid) {
                    return;
                }
                if bulk {
                    app.bulk.insert(sid.clone());
                }
                app.begin_in(&sid);
            },
        );
    }

    /// Settings: TypeSafe sorts each message first, or does not.
    pub fn set_route_bulk(&mut self, on: bool) {
        self.route_bulk = on;
        self.save("the router setting", |db| {
            db.set_setting(crate::persist::ROUTE_BULK, &on)
        });
    }

    /// Asks again after a reply that was stopped or failed: that reply goes, and a new run
    /// answers the same message.
    pub fn retry(&mut self) {
        if self.busy() || !self.can_answer() {
            return;
        }
        let Some(agent) = self.roster.current_mut() else {
            return;
        };
        let chat = agent.chat_mut();
        let redo = matches!(
            chat.messages.last(),
            Some(Message::Assistant {
                outcome: Outcome::Stopped | Outcome::Failed(_),
                ..
            })
        );
        if !redo {
            return;
        }
        chat.messages.pop();
        let (sid, seq) = (chat.id.clone(), chat.messages.len());
        self.save("the chat", |db| db.delete_messages_from(&sid, seq));
        self.begin();
    }

    /// Stops the open chat's reply; what was written stays. A message waiting to go comes back
    /// to the box instead of going.
    pub fn stop(&mut self) {
        if let Some(id) = self.current().map(|a| a.chat().id.clone()) {
            self.cancel_session(&id);
            self.unqueue();
        }
    }

    /// Starts a run that answers the open chat's last message.
    fn begin(&mut self) {
        if let Some(id) = self.current().map(|a| a.chat().id.clone()) {
            self.begin_in(&id);
        }
    }

    /// Starts a run that answers the last message of a chat, which need not be the open one (a
    /// command can finish after you have gone to another chat).
    pub(crate) fn begin_in(&mut self, sid: &str) {
        if self.busy_in(sid) {
            return;
        }
        // Back from writing a summary: the same run carries on.
        let resumed = self.resuming.remove(sid);
        let Some(agent) = self.roster.owner_of(sid) else {
            return;
        };
        let Some(chat) = agent.sessions.iter().find(|s| s.id == sid) else {
            return;
        };
        let ModelStatus::Ready(model) = self.providers.status(agent.model.as_ref()) else {
            return;
        };
        let sid = sid.to_owned();
        let turns = build_turns(&chat.messages);
        if turns.last().is_none_or(|t| t.role == Role::Assistant) {
            return;
        }
        // What this run answers: your message, or the tool results that came back.
        let trailing: Vec<&Turn> = turns
            .iter()
            .rev()
            .take_while(|t| t.role != Role::Assistant)
            .collect();
        let user: String = trailing
            .iter()
            .rev()
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        // Named for what came back: an answer of yours, or a command's output.
        let names: Vec<&str> = trailing
            .iter()
            .filter(|t| t.role == Role::Tool)
            .filter_map(|t| {
                turns
                    .iter()
                    .flat_map(|a| &a.calls)
                    .find(|c| Some(&c.id) == t.call_id.as_ref())
                    .map(|c| c.name.as_str())
            })
            .collect();
        let asked = names.contains(&crate::tools::ASK);
        let user_name = (!names.is_empty()).then(|| {
            if names.iter().all(|n| *n == crate::tools::ASK) {
                "Answer to your question"
            } else {
                "Tool result"
            }
        });
        // What tools gave back carries the run on; something you said starts a new one.
        let carries_on = (resumed || !asked && trailing.iter().all(|t| t.role == Role::Tool))
            && self.traces.contains_key(&sid);
        let (brief, skills) = self.brief_of(agent);
        let brief = crate::delegate::lead_brief(&brief, &agent.subagents);
        let mut tools = crate::delegate::tools_for(
            agent,
            &skills,
            self.answerers(),
            &crate::mcp::specs(&self.mcp.servers),
        );
        self.without_memory_off(&mut tools);
        let missing = crate::tools::missing(&agent.tools, &tools, &self.mcp.servers);
        let brief = crate::tools::within(&brief, &missing);
        // A list-and-judge task reads through a script, not a call at a time; a lead with a team
        // hands it on instead.
        let brief = if self.bulk.contains(&sid) && agent.subagents.is_empty() {
            let (kept, hidden) = crate::delegate::without_readers(tools);
            tools = kept;
            crate::delegate::bulk_brief(&brief, &hidden, self.typesafe_connected())
        } else {
            brief
        };
        // Its saved workflows come last, so running one that fits outranks every other approach.
        let brief = match self.workflows_brief(&agent.id) {
            Some(flows) => format!("{brief}\n\n{flows}"),
            None => brief,
        };
        let system = Some(brief.clone()).filter(|p| !p.trim().is_empty());
        // The chat's secrets, numbered from its start, so each keeps its placeholder.
        let mut hidden = self.guard.chat_hidden(
            system.as_deref(),
            &chat.messages,
            self.outside_person(&sid).is_some(),
        );
        let can_think = self
            .providers
            .model_info(&model)
            .is_none_or(|i| crate::models::can_think(&i.caps));
        let mut context = crate::context::now_text(&self.workdir_of(&sid));
        if let Some(line) = self.channel_context(&sid) {
            context.push('\n');
            context.push_str(&line);
        }
        let mut request = Request {
            model: model.id.clone(),
            system,
            context: Some(context.clone()),
            think: think_of(self.effort).filter(|_| can_think),
            turns: turns.clone(),
            tools,
            cache_key: Some(sid.clone()),
        };
        // A chat carried on from a channel can message its person there, and send files privately.
        for tool in self.bound_channel_tools(&sid) {
            if !request.tools.iter().any(|t| t.name == tool.name) {
                request.tools.push(tool);
            }
        }
        // Older tool results and pictures are trimmed from what is sent when it would come near the
        // model's limit; the chat keeps them. If that is not enough, the older messages are
        // summarized first, and then this goes on; if there is nothing left to summarize and it
        // still cannot fit, it fails here rather than at the provider.
        let limit = self.context_limit(&model);
        let fitted = crate::window::fit(
            &mut request,
            limit,
            crate::window::measured(&chat.messages, &self.providers.model_name(&model)),
            false,
        );
        let summary = fitted
            .over(limit)
            .then(|| crate::window::summary_cut(&chat.messages))
            .flatten()
            .map(|cut| {
                let ask = crate::window::summary_request(&model.id, &chat.messages[..cut], limit);
                (cut, ask)
            });
        let guarded = self.guard.request(request.clone(), &mut hidden);
        // Outside text still in what is sent: while it is, calls that act wait for you.
        let outside = self
            .outside_in_sent(&sid, &chat.messages, &request.turns)
            .or_else(|| self.steering_tools(&request.tools));
        let refuse = (summary.is_none() && fitted.too_big(limit)).then(|| {
            let tokens = |n: u32| crate::ui::usage::tokens(u64::from(n));
            format!(
                "This chat is too long for {}, even with older parts trimmed and summarized: it would be sent about {} tokens and takes {}. Shorten your last message, or type /clear to start fresh.",
                self.providers.model_name(&model),
                tokens(fitted.size),
                tokens(limit.unwrap_or(0)),
            )
        });
        let agent_id = agent.id.clone();
        let mut setup = Vec::new();
        if !carries_on {
            let mut trace = Trace::new(Run::new(
                &new_id(),
                &agent.id,
                &agent.name,
                &sid,
                model.clone(),
            ));
            // The run records what the model was told: secrets as their placeholders.
            let skills: Vec<crate::skills::Skill> = skills
                .iter()
                .map(|s| crate::skills::Skill {
                    name: s.name.clone(),
                    description: hidden.hide(&s.description),
                })
                .collect();
            setup = trace.setup(&Setup {
                brief: &hidden.hide(&brief),
                skills: &skills,
                context: &context,
                tools: &request.tools,
                user: &hidden.hide(&user),
                user_name,
            });
            // The chat's run before this one is over, whatever it was waiting for.
            if let Some(mut old) = self.traces.insert(sid.clone(), trace) {
                old.stop();
                self.save_run(&old.run, &[]);
            }
        }
        match &outside {
            Some(what) => self.tainted.insert(sid.clone(), what.clone()),
            None => self.tainted.remove(&sid),
        };
        let taint_on = self.guard.on(crate::guard::Pack::Taint);
        let Some(trace) = self.traces.get_mut(&sid) else {
            return;
        };
        if carries_on {
            trace.resume();
        }
        setup.extend(trace.hid(hidden.len(), &hidden.describe()));
        setup.extend(trace.stripped(guarded.stripped()));
        if taint_on {
            setup.extend(outside.as_deref().and_then(|what| trace.outside(what)));
        }
        let run = trace.run.clone();
        let mut live = Live::new(&run.id, &agent_id, model.clone());
        live.sent = transcript(&guarded.request().turns);
        live.trimmed = fitted.trimmed;
        live.request = Some(request);
        live.hidden = hidden.clone();
        let cancel = Arc::clone(&live.cancel);
        let target = self.target_for(&model.provider);
        if !carries_on {
            self.save("the run", |db| db.start_run(&run));
        }
        self.save_run(&run, &setup);
        if let Some((cut, ask)) = summary
            && self.summarize(&sid, &model, cut, ask, hidden)
        {
            return;
        }
        if let Some(agent) = self.roster.agent_mut(&agent_id) {
            agent.status = AgentStatus::Running;
            if let Some(chat) = agent.sessions.iter_mut().find(|s| s.id == sid) {
                chat.messages
                    .push(Message::reply("", Some(run.id.clone()), Outcome::Working));
            }
        }
        self.live.insert(sid.clone(), live);
        self.beat();
        match (refuse, target) {
            (Some(why), _) | (None, Err(why)) => self.settle(&sid, &run.id, Err(Error::Setup(why))),
            (None, Ok((endpoint, credential))) => {
                self.stream(sid, run.id, endpoint, credential, guarded, cancel);
            }
        }
    }

    /// Writes a summary of chat `sid`'s messages before `cut` in the background, then carries on
    /// with the same run (see `docs/context.md`). Returns false, changing nothing, when the model
    /// cannot be asked.
    fn summarize(
        &mut self,
        sid: &str,
        model: &ModelRef,
        cut: usize,
        ask: Request,
        mut hidden: crate::guard::Hidden,
    ) -> bool {
        let Ok((endpoint, credential)) = self.target_for(&model.provider) else {
            return false;
        };
        let ask = self.guard.request(ask, &mut hidden);
        let cancel = Arc::new(AtomicBool::new(false));
        self.summarizing.insert(sid.to_owned(), Arc::clone(&cancel));
        if let Some(agent) = self.roster.owner_of_mut(sid) {
            agent.status = AgentStatus::Running;
        }
        self.beat();
        let (sid, who) = (sid.to_owned(), self.providers.label_of(&model.provider));
        let (sent, began) = (transcript(&ask.request().turns), Instant::now());
        self.spawn(
            move || completion::complete(&endpoint, credential.as_ref(), &ask, &cancel),
            move |app, got| app.summarized(&sid, cut, &sent, began, &who, got, &hidden),
        );
        true
    }

    /// The summary came back: it goes in the chat and the run carries on, or the reply fails
    /// saying why. Nothing happens if it was stopped meanwhile.
    #[expect(
        clippy::too_many_arguments,
        reason = "what a summary's worker carries back, each part used once"
    )]
    fn summarized(
        &mut self,
        sid: &str,
        cut: usize,
        sent: &str,
        began: Instant,
        who: &str,
        got: Result<Completion, Error>,
        hidden: &crate::guard::Hidden,
    ) {
        if self.summarizing.remove(sid).is_none() {
            return;
        }
        let (text, tokens, failure) = match got {
            Ok(c) if !c.text.trim().is_empty() => (c.text.trim().to_owned(), c.tokens, None),
            Ok(c) => (
                String::new(),
                c.tokens,
                Some(format!("{who} sent back an empty summary.")),
            ),
            Err(e) => (String::new(), Tokens::default(), Some(e.describe(who))),
        };
        let status = if failure.is_some() {
            Status::Error
        } else {
            Status::Ok
        };
        let steps = self
            .traces
            .get_mut(sid)
            .map(|t| {
                let mut steps = t.reply(&Reply {
                    sent,
                    text: &text,
                    reasoning: "",
                    calls: &[],
                    failure: failure.as_deref(),
                    status,
                    tokens,
                    began,
                    first: None,
                });
                if let Some(call) = steps.first_mut() {
                    call.name = crate::window::SUMMARY_STEP.to_owned();
                }
                steps
            })
            .unwrap_or_default();
        self.record(sid, &steps);
        let run = self.traces.get(sid).map(|t| t.run.id.clone());
        // A summary of outside text carries it on.
        let outside = self
            .roster
            .owner_of(sid)
            .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
            .and_then(|chat| self.outside_in(sid, &chat.messages[..cut.min(chat.messages.len())]));
        let message = match &failure {
            None => Message::Summary {
                text: hidden.reveal(&text),
                keeps: 0,
                outside,
            },
            Some(why) => Message::reply(
                "",
                run,
                Outcome::Failed(format!(
                    "Could not summarize the earlier messages to make room: {why}"
                )),
            ),
        };
        let mut saved = None;
        if let Some(chat) = self
            .roster
            .owner_of_mut(sid)
            .and_then(|a| a.sessions.iter_mut().find(|s| s.id == sid))
        {
            let mut message = message;
            if let Message::Summary { keeps, .. } = &mut message {
                *keeps = chat.messages.len().saturating_sub(cut);
            }
            chat.messages.push(message);
            let seq = chat.messages.len() - 1;
            saved = Some((chat.id.clone(), seq, chat.messages[seq].clone()));
        }
        if let Some((id, seq, m)) = saved {
            self.save("the summary", |db| db.put_message(&id, seq, &m));
        }
        if failure.is_none() {
            self.resuming.insert(sid.to_owned());
            self.begin_in(sid);
            return;
        }
        self.refresh_status_of(sid);
        self.send_queued(sid);
        self.fire_settled(sid, Status::Error, failure.as_deref());
    }

    /// The provider refused the call as too long even trimmed: the reply being written is put
    /// aside, the older messages summarized, and the run carries on after. Returns false, changing
    /// nothing, when there is nothing to summarize.
    fn summarize_refused(&mut self, sid: &str) -> bool {
        let Some(live) = self.live.get(sid) else {
            return false;
        };
        let (model, hidden) = (live.model.clone(), live.hidden.clone());
        let Some(messages) = self
            .roster
            .owner_of(sid)
            .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
            .map(|s| &s.messages)
        else {
            return false;
        };
        let writing = matches!(
            messages.last(),
            Some(Message::Assistant {
                outcome: Outcome::Working,
                ..
            })
        );
        let before = &messages[..messages.len() - usize::from(writing)];
        let Some(cut) = crate::window::summary_cut(before) else {
            return false;
        };
        let ask =
            crate::window::summary_request(&model.id, &before[..cut], self.context_limit(&model));
        if self.target_for(&model.provider).is_err() {
            return false;
        }
        let Some(live) = self.live.remove(sid) else {
            return false;
        };
        let steps = self
            .traces
            .get_mut(sid)
            .map(|t| {
                t.reply(&Reply {
                    sent: &live.sent,
                    text: "",
                    reasoning: &live.reasoning,
                    calls: &[],
                    failure: Some(
                        "Too long for the model, even trimmed. The earlier messages are summarized, then it goes again.",
                    ),
                    status: Status::Error,
                    tokens: live.tokens,
                    began: live.began,
                    first: live.first,
                })
            })
            .unwrap_or_default();
        self.record(sid, &steps);
        if writing
            && let Some(chat) = self
                .roster
                .owner_of_mut(sid)
                .and_then(|a| a.sessions.iter_mut().find(|s| s.id == sid))
        {
            chat.messages.pop();
        }
        self.summarize(sid, &model, cut, ask, hidden)
    }

    /// The brief an agent is given (its system prompt, then the notes it keeps), and each of its
    /// skills still in the folder, which the skill tool offers by description.
    pub(crate) fn brief_of(
        &self,
        agent: &crate::agents::Agent,
    ) -> (String, Vec<crate::skills::Skill>) {
        let notes = match self.notes_on {
            true => crate::notes::brief(&self.notes, &agent.id),
            false => String::new(),
        };
        let brief = match (agent.prompt.trim().is_empty(), notes.is_empty()) {
            (_, true) => agent.prompt.clone(),
            (true, false) => notes,
            (false, false) => format!("{}\n\n{notes}", agent.prompt),
        };
        (
            brief,
            crate::skills::chosen(self.skills_dir.as_deref(), &agent.skills),
        )
    }

    /// Settings: agents search their earlier chats, or do not.
    pub fn set_recall_on(&mut self, on: bool) {
        self.recall_on = on;
        self.save("the recall setting", |db| {
            db.set_setting(crate::persist::RECALL, &on)
        });
    }

    /// Settings: agents propose notes and are given the ones saved, or neither.
    pub fn set_notes_on(&mut self, on: bool) {
        self.notes_on = on;
        self.save("the notes setting", |db| {
            db.set_setting(crate::persist::NOTES, &on)
        });
    }

    /// The memory tools Settings has turned off, taken out of `tools`.
    pub(crate) fn without_memory_off(&self, tools: &mut Vec<crate::completion::ToolSpec>) {
        tools.retain(|t| {
            (self.recall_on || t.name != crate::recall::NAME)
                && (self.notes_on || t.name != crate::notes::REMEMBER)
        });
    }

    /// Forgets note `id`.
    pub(crate) fn forget_note(&mut self, id: &str) {
        self.notes.retain(|n| n.id != id);
        self.save("the note", |db| db.delete_note(id));
    }

    /// Saves how chat `sid`'s run stands with the steps it just took, and shows them if the Runs
    /// screen is open.
    pub(crate) fn record(&mut self, sid: &str, steps: &[crate::runs::Step]) {
        let Some(run) = self.traces.get(sid).map(|t| t.run.clone()) else {
            return;
        };
        self.save_run(&run, steps);
        if self.route == Route::Runs {
            self.reload_runs();
        }
    }

    /// Where a provider's chat is, and what to ask it with, or why there is no way to ask it.
    pub(crate) fn target_for(
        &self,
        provider: &str,
    ) -> Result<(Endpoint, Option<Credential>), String> {
        let label = self.providers.label_of(provider);
        let p = self.providers.get(provider).filter(|p| p.connected);
        let endpoint = p
            .and_then(|p| completion::endpoint(&p.id, p.custom, p.base_url.as_deref()))
            .ok_or_else(|| format!("{label} has no chat address to send to."))?;
        let credential = match &self.store {
            Some(db) => db
                .provider_credential(provider)
                .map_err(|e| e.to_string())?,
            None => None,
        };
        if credential.as_ref().is_some_and(Credential::is_subscription)
            && self.subscription_is_stale(provider)
        {
            return Err(format!(
                "{label}'s sign-in has expired. Disconnect it on the Providers page, then sign in again."
            ));
        }
        if credential.is_none() && !p.is_some_and(|p| p.custom) {
            return Err(format!(
                "{label} has no saved sign-in. Connect it again on the Providers page."
            ));
        }
        Ok((endpoint, credential))
    }

    /// Whether a subscription's access token is close enough to expiry that a request may see it
    /// run out. The ticker refreshes it; this only catches the gap before the next tick.
    fn subscription_is_stale(&self, provider: &str) -> bool {
        let Some(tokens) = self
            .store
            .as_ref()
            .and_then(|db| db.subscription_tokens(provider).ok().flatten())
        else {
            return false;
        };
        tokens.is_stale(crate::app::now())
    }

    /// Asks the model on a worker thread; the reply arrives through [`App::apply`] and the end
    /// through [`App::settle`]. With no running app (tests) it all happens on the spot.
    fn stream(
        &mut self,
        sid: String,
        rid: String,
        endpoint: Endpoint,
        credential: Option<Credential>,
        request: crate::guard::Guarded,
        cancel: Arc<AtomicBool>,
    ) {
        self.fire_before_model(&sid, request.request());
        let ask = move |emit: &mut dyn FnMut(Event)| {
            completion::run(&endpoint, credential.as_ref(), &request, &cancel, emit)
        };
        match crate::app::handle() {
            Some(handle) => {
                let handle = handle.clone();
                std::thread::spawn(move || {
                    let (mut pending, mut last) = (Vec::new(), Instant::now());
                    let send = |events: Vec<Event>| {
                        let (sid, rid) = (sid.clone(), rid.clone());
                        handle.update(move |app, _| app.apply(&sid, &rid, events));
                    };
                    let result = ask(&mut |ev| {
                        pending.push(ev);
                        if last.elapsed() >= FLUSH {
                            send(std::mem::take(&mut pending));
                            last = Instant::now();
                        }
                    });
                    if !pending.is_empty() {
                        send(pending);
                    }
                    handle.update(move |app, _| app.settle(&sid, &rid, result));
                });
            }
            None => {
                let mut events = Vec::new();
                let result = ask(&mut |ev| events.push(ev));
                self.apply(&sid, &rid, events);
                self.settle(&sid, &rid, result);
            }
        }
    }

    fn is_live(&self, sid: &str, rid: &str) -> bool {
        self.live.get(sid).is_some_and(|l| l.run_id == rid)
    }

    /// What the model said so far goes into the chat. Ignored once its run has ended.
    pub fn apply(&mut self, sid: &str, rid: &str, events: Vec<Event>) {
        if !self.is_live(sid, rid) {
            return;
        }
        let (mut text, mut thinking, mut calls) = (String::new(), String::new(), Vec::new());
        if let Some(live) = self.live.get_mut(sid) {
            if live.first.is_none() && !events.iter().all(|e| matches!(e, Event::Usage(_))) {
                live.first = Some(live.began.elapsed());
            }
            for ev in events {
                match ev {
                    Event::Text(t) => text.push_str(&t),
                    Event::Reasoning(t) => thinking.push_str(&t),
                    Event::ToolCall(call) => calls.push(call),
                    Event::Usage(t) => live.tokens.update(t),
                }
            }
            live.reasoning.push_str(&thinking);
            if !text.is_empty() && live.thought.is_none() && !live.reasoning.is_empty() {
                live.thought = Some(live.began.elapsed());
            }
        }
        // Found before the chat is borrowed. Only a tool this call offered counts: a name copied
        // from earlier in the chat, or one another agent has, is refused like a made-up one. A
        // TypeSafe tool no one can answer now goes on to be refused saying so, without running.
        let offered = self.live.get(sid).and_then(|l| l.request.as_ref());
        let answerers = self.answerers();
        let known_calls: Vec<bool> = calls
            .iter()
            .map(|c| match offered {
                Some(request) => {
                    request.tools.iter().any(|t| t.name == c.name)
                        || crate::tools::needs_typesafe(&c.name) && !answerers.can(&c.name)
                }
                None => self.tool_known(&c.name),
            })
            .collect();
        if let Some(Message::Assistant {
            text: body,
            thinking: thought,
            tools,
            ..
        }) = self
            .roster
            .owner_of_mut(sid)
            .and_then(|a| a.sessions.iter_mut().find(|s| s.id == sid))
            .and_then(|s| s.messages.last_mut())
        {
            body.push_str(&text);
            let room = THINKING_LIMIT.saturating_sub(thought.len());
            if room > 0 {
                let (kept, cut) = crate::runs::clip(&thinking, room);
                thought.push_str(&kept);
                if cut {
                    thought.push_str("\n\n…");
                }
            }
            for (call, known) in calls.into_iter().zip(known_calls) {
                // A tool the model made up is answered at once.
                tools.push(ToolCall {
                    summary: crate::tools::summary(&call.name, &call.args),
                    output: (!known)
                        .then(|| format!("Error: there is no tool called {}.", call.name)),
                    name: call.name,
                    id: call.id,
                    args: call.args,
                    trip: None,
                    outside: None,
                });
            }
        }
    }

    /// The run ends, however it ended: the reply is marked and saved and the run recorded. Does
    /// nothing if the run already ended (stopped, say, before the network gave up).
    pub fn settle(&mut self, sid: &str, rid: &str, result: Result<(), Error>) {
        if !self.is_live(sid, rid) {
            return;
        }
        if result == Err(Error::TooLong) && (self.retry_trimmed(sid) || self.summarize_refused(sid))
        {
            return;
        }
        let Some(live) = self.live.remove(sid) else {
            return;
        };
        let who = self.providers.label_of(&live.model.provider);
        let model_name = self.providers.model_name(&live.model);
        let elapsed = live.began.elapsed();
        // The reply as the model wrote it, placeholders and all, for the run; the chat keeps it
        // with the hidden values put back.
        let (mut reply, mut called, mut shown) = (String::new(), Vec::new(), String::new());
        if let Some(Message::Assistant {
            text,
            thinking,
            tools,
            ..
        }) = self
            .roster
            .owner_of_mut(sid)
            .and_then(|a| a.sessions.iter_mut().find(|s| s.id == sid))
            .and_then(|s| s.messages.last_mut())
        {
            reply = text.clone();
            called = tools.clone();
            *text = live.hidden.reveal(text);
            *thinking = live.hidden.reveal(thinking);
            shown = text.clone();
        }
        let result = match result {
            Ok(()) if reply.is_empty() && called.is_empty() => {
                Err(Error::Setup(format!("{who} sent back an empty reply.")))
            }
            other => other,
        };
        let (outcome, status, failure) = match &result {
            Ok(()) => (Outcome::Done, Status::Ok, None),
            Err(Error::Cancelled) => (Outcome::Stopped, Status::Cancelled, None),
            Err(e) => {
                let why = e.describe(&who);
                (Outcome::Failed(why.clone()), Status::Error, Some(why))
            }
        };
        let stats = (status == Status::Ok).then(|| Stats {
            model: model_name,
            tokens: live.tokens.output.unwrap_or(0),
            seconds: elapsed.as_secs_f32(),
            context: live
                .tokens
                .input
                .map(|i| i.saturating_add(live.tokens.output.unwrap_or(0))),
            trimmed: (live.trimmed > 0).then_some(live.trimmed),
        });
        let thought = live.thought.map(|d| d.as_secs_f32());

        // The reply in the chat, saved with how it ended.
        let mut saved = None;
        if let Some(chat) = self
            .roster
            .owner_of_mut(sid)
            .and_then(|a| a.sessions.iter_mut().find(|s| s.id == sid))
            && let Some(seq) = chat.messages.len().checked_sub(1)
            && let Some(Message::Assistant {
                thought_secs,
                stats: slot,
                outcome: slot_outcome,
                ..
            }) = chat.messages.last_mut()
        {
            *thought_secs = thought;
            *slot = stats;
            *slot_outcome = outcome;
            saved = Some((chat.id.clone(), seq, chat.messages[seq].clone()));
        }
        if let Some((id, seq, m)) = saved {
            self.save("the reply", |db| db.put_message(&id, seq, &m));
        }

        let steps = self.traces.get_mut(sid).map(|trace| {
            trace.reply(&Reply {
                sent: &live.sent,
                text: &reply,
                reasoning: &live.reasoning,
                calls: &called,
                failure: failure.as_deref(),
                status,
                tokens: live.tokens,
                began: live.began,
                first: live.first,
            })
        });
        self.record(sid, &steps.unwrap_or_default());
        if let Some(why) = &failure {
            self.fire(
                sid,
                crate::hooks::Event::OnError,
                serde_json::json!({"error": why}),
            );
        } else if status == Status::Ok {
            let calls: Vec<&str> = called.iter().map(|c| c.name.as_str()).collect();
            self.fire(
                sid,
                crate::hooks::Event::AfterModel,
                serde_json::json!({"text": reply, "tool_calls": calls, "output_tokens": live.tokens.output}),
            );
        }

        // The calls it asked for run now, once the guard has looked at them: a risky one waits
        // for your go-ahead, and the others with it.
        if status == Status::Ok {
            if self.review_calls(sid, &live.hidden) {
                // Held: you can answer on the channel approvals go to, as well as here.
                self.offer_holds(sid, &live.hidden);
            } else {
                self.hook_then_dispatch(sid);
            }
        }
        // Idle only if nothing it asked for is running: a command that began is still the agent
        // at work.
        self.refresh_status(&live.agent_id);
        if !self.busy_in(sid) {
            let ended = match status {
                Status::Ok => "done",
                Status::Cancelled => "stopped",
                _ => "failed",
            };
            self.fire(
                sid,
                crate::hooks::Event::AfterAgent,
                serde_json::json!({"status": ended, "reply": shown, "error": failure}),
            );
            if status == Status::Ok {
                self.score_run(sid);
            }
        }
        // The turn is over (nothing more runs in the chat): a chat carried on from a channel gets
        // what the agent wrote, before a message waiting for it goes.
        let told = !self.busy_in(sid) && self.channel_turn_over(sid, status, failure.as_deref());
        // Your message that waited for this reply goes now, unless you stopped the reply or the
        // agent carries on.
        if status != Status::Cancelled {
            self.send_queued(sid);
        }
        // The turn is over and you did not stop it yourself. A schedule's fire says so itself,
        // once it ends; a channel's chat was told above.
        if !told
            && status != Status::Cancelled
            && !self.busy_in(sid)
            && self.firing_in(sid).is_none()
        {
            self.tell_finished(sid, &shown, failure.as_deref());
        }
        self.fire_settled(sid, status, failure.as_deref());
    }

    /// Runs the calls waiting in chat `sid`'s last reply: quick ones at once, commands one after
    /// another, team members side by side.
    pub(crate) fn dispatch_calls(&mut self, sid: &str) {
        self.run_file_tools(sid);
        self.run_skill_calls(sid);
        self.run_recall_calls(sid);
        self.run_remember_calls(sid);
        self.run_process_calls(sid);
        self.run_teach_calls(sid);
        self.run_schedule_calls(sid);
        self.run_workflow_tool_calls(sid);
        self.run_mcp_server_calls(sid);
        self.run_agent_calls(sid);
        self.run_notify_calls(sid);
        self.run_setup_calls(sid);
        self.start_delegations(sid);
        self.start_next_command(sid);
        // Calls answered at once (a tool the model made up) have nothing that will finish and
        // carry the run on, so a reply whose calls all came back that way carries on here.
        let answered = self
            .roster
            .owner_of(sid)
            .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
            .is_some_and(|chat| {
                matches!(
                    chat.messages.last(),
                    Some(Message::Assistant { tools, .. })
                        if !tools.is_empty() && tools.iter().all(|t| t.output.is_some())
                )
            });
        if answered {
            self.begin_in(sid);
        }
    }

    /// Says in a desktop notification that chat `sid`'s turn is over, unless the window is in
    /// front of you (shown and focused).
    fn tell_finished(&self, sid: &str, reply: &str, failure: Option<&str>) {
        let seen = self.focused && crate::app::handle().is_some_and(|h| h.is_visible());
        if seen {
            return;
        }
        let title = self
            .roster
            .owner_of(sid)
            .map_or("Oido", |a| a.name.as_str())
            .to_owned();
        let body = match failure {
            Some(why) => why.to_owned(),
            None if self.pending_call_in(sid, crate::tools::ASK).is_some() => {
                "Asks you something.".to_owned()
            }
            None if self.holding_in(sid) => "Needs your go-ahead to carry on.".to_owned(),
            None if reply.trim().is_empty() => "Done.".to_owned(),
            None => crate::notify::excerpt(reply),
        };
        crate::notify::post(crate::notify::Note {
            title,
            body,
            chat: Some(sid.to_owned()),
        });
    }

    /// The provider refused the call as too long: it goes again at once with all the older tool
    /// results and pictures trimmed, the refusal recorded in the run. Once only, and only when there
    /// is something to trim; otherwise returns false and the reply fails.
    fn retry_trimmed(&mut self, sid: &str) -> bool {
        let Some(live) = self.live.get(sid).filter(|l| !l.retried) else {
            return false;
        };
        let (Some(mut request), model) = (live.request.clone(), live.model.clone()) else {
            return false;
        };
        let Some(messages) = self
            .roster
            .owner_of(sid)
            .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
            .map(|s| &s.messages)
        else {
            return false;
        };
        // From the chat again: what went before may already have been trimmed less.
        request.turns = build_turns(messages);
        let trimmed = crate::window::fit(&mut request, None, None, true).trimmed;
        if trimmed == 0 {
            return false;
        }
        let Ok((endpoint, credential)) = self.target_for(&model.provider) else {
            return false;
        };
        let Some(live) = self.live.get_mut(sid) else {
            return false;
        };
        let guarded = self.guard.request(request.clone(), &mut live.hidden);
        let refused = Reply {
            sent: &live.sent,
            text: "",
            reasoning: &live.reasoning,
            calls: &[],
            failure: Some(
                "Too long for the model. Sent again with the older tool results and pictures trimmed.",
            ),
            status: Status::Error,
            tokens: live.tokens,
            began: live.began,
            first: live.first,
        };
        let steps = self
            .traces
            .get_mut(sid)
            .map(|t| t.reply(&refused))
            .unwrap_or_default();
        live.sent = transcript(&guarded.request().turns);
        live.trimmed = trimmed;
        live.retried = true;
        live.request = Some(request);
        (live.began, live.first, live.thought) = (Instant::now(), None, None);
        live.tokens = Tokens::default();
        live.reasoning.clear();
        let (rid, cancel) = (live.run_id.clone(), Arc::clone(&live.cancel));
        self.record(sid, &steps);
        self.stream(sid.to_owned(), rid, endpoint, credential, guarded, cancel);
        true
    }

    /// Ends the chat's reply as stopped, if it has one being written.
    pub(crate) fn cancel_session(&mut self, sid: &str) {
        self.resuming.remove(sid);
        if self.routing.remove(sid) {
            self.refresh_status_of(sid);
        }
        // A plan being made or run is told to stop; it reports back and clears itself.
        if let Some(flag) = self.planning.get(sid) {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(flag) = self.summarizing.remove(sid) {
            flag.store(true, Ordering::Relaxed);
            if let Some(t) = self.traces.get_mut(sid) {
                t.stop();
                let run = t.run.clone();
                self.save_run(&run, &[]);
            }
            self.refresh_status_of(sid);
        }
        self.processes.stop_chat(sid);
        self.stop_hooking(sid);
        if let Some(job) = self.commands.get(sid) {
            job.cancel.store(true, Ordering::Relaxed);
            let call = job.call.clone();
            self.command_done(
                sid,
                &call,
                crate::command::Finish::Stopped(STOPPED_TOLD.to_owned()),
            );
        }
        self.halt_delegations(sid);
        if let Some(live) = self.live.get(sid) {
            live.cancel.store(true, Ordering::Relaxed);
            let rid = live.run_id.clone();
            self.settle(sid, &rid, Err(Error::Cancelled));
        }
    }

    // ---- questions the agent asked

    /// The open chat ends with something the agent asked of you (a question, a command to allow)
    /// that is not settled yet.
    pub fn awaiting_answer(&self) -> bool {
        self.current()
            .is_some_and(|a| self.awaiting_in(&a.chat().id))
    }

    /// [`App::awaiting_answer`] for chat `sid`, open or not: a question, or a call held by a
    /// guardrail for your go-ahead.
    pub(crate) fn awaiting_in(&self, sid: &str) -> bool {
        self.holding_in(sid)
            || self
                .roster
                .owner_of(sid)
                .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
                .is_some_and(|chat| {
                    matches!(
                        chat.messages.last(),
                        Some(Message::Assistant { tools, .. })
                            if tools.iter().any(|t| crate::tools::needs_you(&t.name) && t.output.is_none())
                    )
                })
    }

    /// The first call of `name` in the open chat that has no result yet.
    fn pending_call(&self, name: &str) -> Option<String> {
        let sid = self.current()?.chat().id.clone();
        self.pending_call_in(&sid, name)
    }

    /// [`App::pending_call`] in chat `sid`, open or not.
    pub(crate) fn pending_call_in(&self, sid: &str, name: &str) -> Option<String> {
        let chat = self
            .roster
            .owner_of(sid)?
            .sessions
            .iter()
            .find(|s| s.id == sid)?;
        match chat.messages.last()? {
            Message::Assistant { tools, .. } => tools
                .iter()
                .find(|t| t.name == name && t.output.is_none())
                .map(|t| t.id.clone()),
            _ => None,
        }
    }

    /// Gives a waiting call its result, in the chat that holds it. When nothing in that message is
    /// left waiting and `carry_on`, the agent continues with a new run.
    pub(crate) fn resolve_now(&mut self, sid: &str, call_id: &str, output: String, carry_on: bool) {
        self.hooked.remove(call_id);
        // Whether what came back is outside text: a web page, an MCP tool's result, a file or a
        // command's output where the folder is not trusted, an answer from a person not trusted.
        let trust_folder = self.roster.owner_of(sid).is_none_or(|a| a.trust_workdir);
        let person = self.outside_person(sid);
        let injection_on = self.guard.on(crate::guard::Pack::Injection);
        let Some(chat) = self
            .roster
            .owner_of_mut(sid)
            .and_then(|a| a.sessions.iter_mut().find(|s| s.id == sid))
        else {
            return;
        };
        // Only the newest assistant message can be waiting.
        let Some((seq, Message::Assistant { tools, .. })) = chat
            .messages
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, m)| matches!(m, Message::Assistant { .. }))
        else {
            return;
        };
        let Some(call) = tools
            .iter_mut()
            .find(|t| t.id == call_id && t.output.is_none())
        else {
            return;
        };
        call.output = Some(output.clone());
        // Only what actually ran brought anything in; a refusal is the app's own words.
        let ran = call.trip.as_ref().is_none_or(|t| !t.state.stopped());
        if call.outside.is_none() && ran {
            let source = crate::guard::taint::result_source(&call.name, trust_folder)
                .map(str::to_owned)
                .or_else(|| person.filter(|_| call.name == crate::tools::ASK));
            // Text that tries to give orders is outside text, whatever its source.
            call.outside = if injection_on {
                crate::guard::injection::describe(source.as_deref(), &output)
            } else {
                source
            };
        }
        let waiting = tools.iter().any(|t| t.output.is_none());
        let saved = (chat.id.clone(), seq, chat.messages[seq].clone());
        self.save("the reply", |db| {
            db.put_message(&saved.0, saved.1, &saved.2)
        });
        let step = self.traces.get_mut(sid).and_then(|trace| {
            let step = trace.tool_done(call_id, &output);
            if !carry_on {
                trace.stop();
            }
            step
        });
        self.record(sid, step.as_slice());
        if carry_on && !waiting {
            self.begin_in(sid);
        }
        // Stopped with no new run to come: a scheduled fire in this chat may be over.
        if !carry_on {
            self.fire_settled(sid, Status::Cancelled, None);
        }
    }

    /// Answers the question being asked with `text`.
    pub fn answer(&mut self, text: &str) {
        if text.trim().is_empty() || self.busy() {
            return;
        }
        let (Some(sid), Some(call)) = (
            self.current().map(|a| a.chat().id.clone()),
            self.pending_call(crate::tools::ASK),
        ) else {
            return;
        };
        self.answer_text = rune::TextEdit::new("");
        self.picks.clear();
        self.resolve(&sid, &call, text.trim().to_owned(), true);
    }

    /// Notes that chat `sid` is running a job for `call`, and gives the flag that asks it to end.
    pub(crate) fn track(&mut self, sid: &str, call: &str) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        self.commands.insert(
            sid.to_owned(),
            Running {
                call: call.to_owned(),
                cancel: Arc::clone(&cancel),
                stage: None,
            },
        );
        cancel
    }

    /// Starts the first command the agent asked for that has not run, if none is running. Commands
    /// run as soon as they are asked for, one after another, each in the agent's working folder.
    /// Returns whether one started.
    pub(crate) fn start_next_command(&mut self, sid: &str) -> bool {
        if self.commands.contains_key(sid) {
            return false;
        }
        let Some(agent) = self.roster.owner_of(sid) else {
            return false;
        };
        let Some(Message::Assistant { tools, .. }) = agent
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .and_then(|s| s.messages.last())
        else {
            return false;
        };
        let Some(call) = tools
            .iter()
            .find(|t| crate::tools::is_job(&t.name) && t.output.is_none())
        else {
            return false;
        };
        let (id, args, name) = (call.id.clone(), call.args.clone(), call.name.clone());
        let sid = sid.to_owned();
        if name == crate::tools::RUN_WORKFLOW {
            self.start_workflow_call(&sid, &id, &args);
            return true;
        }
        if name == crate::tools::SCRIPT {
            self.start_script_call(&sid, &id, &args);
            return true;
        }
        if name == crate::script_maker::NAME {
            self.start_make_script(&sid, &id, &args);
            return true;
        }
        if name == crate::connector::jev::NAME {
            self.start_jev_call(&sid, &id, &args);
            return true;
        }
        if crate::tools::needs_typesafe(&name) {
            self.start_typesafe_call(&sid, &id, &name, &args);
            return true;
        }
        if crate::mcp::is_tool(&name) {
            self.start_mcp_call(&sid, &id, &name, &args);
            return true;
        }
        if name == crate::web::NAME {
            // A fetch cannot be interrupted, only ended by its time limit; Stop discards it.
            let cancel = self.track(&sid, &id);
            self.spawn(
                move || (crate::web::fetch(&args), cancel.load(Ordering::Relaxed)),
                move |app, (text, stopped)| {
                    let finish = if stopped {
                        crate::command::Finish::Stopped("Stopped before the page came back.".into())
                    } else {
                        crate::command::Finish::Done(text)
                    };
                    app.command_done(&sid, &id, finish);
                },
            );
            return true;
        }
        if crate::connector::is_tool(&name) {
            // On its own thread: an action waits for the browser, a page for its load. Stop
            // discards what comes back.
            let cancel = self.track(&sid, &id);
            let (connector, chat) = (self.connector.clone(), sid.clone());
            self.spawn(
                move || {
                    let told = connector.run(&chat, &args);
                    (told, cancel.load(Ordering::Relaxed))
                },
                move |app, (text, stopped)| {
                    let finish = if stopped {
                        crate::command::Finish::Stopped(
                            "Stopped before the browser was done.".into(),
                        )
                    } else {
                        crate::command::Finish::Done(text)
                    };
                    app.command_done(&sid, &id, finish);
                },
            );
            return true;
        }
        let Some(spec) = crate::command::parse(&args) else {
            self.resolve(
                &sid,
                &id,
                "No command was given, so nothing ran.".to_owned(),
                true,
            );
            self.start_next_command(&sid);
            return true;
        };
        let dir = self.workdir_of(&sid);
        if !dir.is_dir() {
            let why = format!(
                "The working folder {} does not exist, so nothing ran. The person can choose another in the agent's settings.",
                dir.display()
            );
            self.resolve(&sid, &id, why, true);
            self.start_next_command(&sid);
            return true;
        }
        if spec.background {
            let told = match self.processes.start(&sid, &spec.command, &dir) {
                Ok(name) => format!(
                    "Started in the background as {name}. It keeps running; follow it with the process tool (read, stop, list). It ends when the person stops or closes this chat, or quits Oido."
                ),
                Err(why) => format!("Error: {why}"),
            };
            self.resolve(&sid, &id, told, true);
            self.start_next_command(&sid);
            return true;
        }
        let cancel = self.track(&sid, &id);
        self.spawn(
            move || crate::command::run(&spec, &dir, &cancel),
            move |app, finish| app.command_done(&sid, &id, finish),
        );
        true
    }

    /// Whether TypeSafe is connected: its tools exist only then.
    pub fn typesafe_connected(&self) -> bool {
        self.providers
            .get(crate::providers::TYPESAFE)
            .is_some_and(|p| p.connected)
    }

    /// What the connected System One backends can answer, without reading keys: what tools can
    /// be offered.
    pub fn answerers(&self) -> crate::typesafe::Answerers {
        crate::typesafe::Answerers {
            typesafe: self.typesafe_connected(),
            questions: self.system_one_with(crate::typesafe::QUESTIONS).is_some(),
            fields: self.system_one_with(crate::typesafe::FIELDS).is_some(),
        }
    }

    /// The first connected System One server with a model for `family` (`questions` or
    /// `fields`, saved as the model's name when it was checked), and that model's id.
    fn system_one_with(&self, family: &str) -> Option<(&crate::providers::Provider, &str)> {
        self.providers
            .list
            .iter()
            .filter(|p| p.connected && crate::providers::is_system_one(&p.id))
            .find_map(|p| {
                let m = self.providers.models.get(&p.id)?;
                let model = m.models.iter().find(|i| i.name == family)?;
                Some((p, model.id.as_str()))
            })
    }

    /// The connected System One backends with their keys, read from the keyring. TypeSafe
    /// connected without a saved key counts as not connected.
    pub fn backends(&self) -> Result<crate::typesafe::Backends, String> {
        use crate::typesafe::Backend;
        let db = self
            .store
            .as_ref()
            .ok_or("there is no database to read the keys from")?;
        let key = |id: &str| {
            db.provider_key(id)
                .map_err(|e| format!("the key could not be read: {e}"))
        };
        let typesafe = match self.typesafe_connected() {
            true => key(crate::providers::TYPESAFE)?
                .map(|k| Backend::typesafe(crate::typesafe::BASE, &k)),
            false => None,
        };
        let server = |family: &str| -> Result<Option<Backend>, String> {
            let Some((p, model)) = self.system_one_with(family) else {
                return Ok(None);
            };
            let k = key(&p.id)?;
            let url = p.base_url.as_deref().unwrap_or_default();
            let k = k.as_deref().map_or("", String::as_str);
            Ok(Some(Backend::server(url, k, &p.label, model)))
        };
        Ok(crate::typesafe::Backends {
            typesafe,
            questions: server(crate::typesafe::QUESTIONS)?,
            fields: server(crate::typesafe::FIELDS)?,
        })
    }

    /// Who answers System One tool `name` now, or why no one can, for the agent.
    pub fn backend_for(&self, name: &str) -> Result<crate::typesafe::Backend, String> {
        self.backends()?
            .for_tool(name)
            .cloned()
            .ok_or_else(|| crate::typesafe::Answerers::why_not(name).to_owned())
    }

    /// The agent put a question to TypeSafe or a System One server: it is asked in the background
    /// like a command, so the answer goes back to the agent when it arrives. Always handles the
    /// call, even to refuse it.
    fn start_typesafe_call(&mut self, sid: &str, call_id: &str, name: &str, args: &str) {
        let to = match self.backend_for(name) {
            Ok(to) => to,
            Err(why) => {
                let told =
                    format!("Error: {why}. The person can connect one on the Providers page.");
                self.resolve(sid, call_id, told, true);
                self.start_next_command(sid);
                return;
            }
        };
        let cancel = self.track(sid, call_id);
        let (sid, id) = (sid.to_owned(), call_id.to_owned());
        let (name, args) = (name.to_owned(), args.to_owned());
        let root = self
            .roster
            .owner_of(&sid)
            .and_then(|a| a.workdir.clone())
            .map(std::path::PathBuf::from);
        self.spawn(
            move || {
                let told = crate::typesafe::run(&to, root.as_deref(), &name, &args);
                if cancel.load(Ordering::Relaxed) {
                    crate::command::Finish::Stopped(format!(
                        "Stopped before {} answered.",
                        to.label
                    ))
                } else {
                    crate::command::Finish::Done(told)
                }
            },
            move |app, finish| app.command_done(&sid, &id, finish),
        );
    }

    /// The agent handed a browsing goal to Jev: driven on its own thread, asking TypeSafe each step,
    /// until it ends or Stop. Always handles the call, even to refuse it.
    fn start_jev_call(&mut self, sid: &str, call_id: &str, args: &str) {
        let key = match (&self.store, self.typesafe_connected()) {
            (Some(db), true) => db
                .provider_key(crate::providers::TYPESAFE)
                .map_err(|e| e.to_string())
                .and_then(|k| k.ok_or_else(|| "TypeSafe has no saved key.".to_owned())),
            _ => Err("browser_jev needs TypeSafe, which is not connected.".to_owned()),
        };
        let key = match key {
            Ok(key) => key,
            Err(why) => {
                let told = format!(
                    "Error: {why} The person can connect it on the Providers page; until then, use the browser tool."
                );
                self.resolve(sid, call_id, told, true);
                self.start_next_command(sid);
                return;
            }
        };
        let cancel = self.track(sid, call_id);
        let (sid, id, args) = (sid.to_owned(), call_id.to_owned(), args.to_owned());
        let (connector, commits) = (self.connector.clone(), self.guard.jev_commits());
        self.spawn(
            move || {
                let told =
                    crate::connector::jev::run(&connector, &sid, &args, &key, commits, &cancel);
                let finish = if cancel.load(Ordering::Relaxed) {
                    crate::command::Finish::Stopped(format!("Stopped by the person.\n{told}"))
                } else {
                    crate::command::Finish::Done(told)
                };
                (sid, finish)
            },
            move |app, (sid, finish)| app.command_done(&sid, &id, finish),
        );
    }

    /// Runs the file tools the agent just asked for, at once: they are quick and stay inside the
    /// agent's working folder. Without a working folder they have nowhere to work, and say so.
    fn run_file_tools(&mut self, sid: &str) {
        let calls: Vec<(String, String, String)> = match self
            .roster
            .owner_of(sid)
            .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
            .and_then(|s| s.messages.last())
        {
            Some(Message::Assistant { tools, .. }) => tools
                .iter()
                .filter(|t| crate::files::is_file_tool(&t.name) && t.output.is_none())
                .map(|t| (t.id.clone(), t.name.clone(), t.args.clone()))
                .collect(),
            _ => return,
        };
        let root = self
            .roster
            .owner_of(sid)
            .and_then(|a| a.workdir.clone())
            .map(std::path::PathBuf::from);
        for (id, name, args) in calls {
            let result = match &root {
                Some(root) => crate::files::run(root, &name, &args),
                None => "Error: this agent has no working folder, so there is nowhere to read or write files. The person can choose one in the agent's settings.".to_owned(),
            };
            self.resolve(sid, &id, result, true);
        }
    }

    /// Answers the calls of the skill tool the agent just made, at once: each is a file read from
    /// the skills folder, of a skill the agent has.
    fn run_skill_calls(&mut self, sid: &str) {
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
                .filter(|t| t.name == crate::tools::SKILL && t.output.is_none())
                .map(|t| (t.id.clone(), t.args.clone()))
                .collect(),
            _ => return,
        };
        let mine = agent.skills.clone();
        for (id, args) in calls {
            let told = crate::skills::run(self.skills_dir.as_deref(), &mine, &args);
            self.resolve(sid, &id, told, true);
        }
    }

    /// Answers the calls of the `recall` tool the agent just made, at once: each is a search of
    /// the agent's earlier chats. What came from a chat carried on from a channel is outside text.
    fn run_recall_calls(&mut self, sid: &str) {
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
                .filter(|t| t.name == crate::recall::NAME && t.output.is_none())
                .map(|t| (t.id.clone(), t.args.clone()))
                .collect(),
            _ => return,
        };
        let agent_id = agent.id.clone();
        for (id, args) in calls {
            let (told, channel) = match crate::recall::parse(&args) {
                Err(why) => (why, false),
                Ok((query, limit)) => {
                    let found = match (&self.store, crate::recall::queries(&query)) {
                        (Some(db), Some((all, any))) => db
                            .search_messages(&agent_id, sid, &all, limit)
                            .and_then(|hits| match hits.is_empty() {
                                true => db.search_messages(&agent_id, sid, &any, limit),
                                false => Ok(hits),
                            }),
                        // No saved chats (a throwaway store), or no word worth looking for.
                        _ => Ok(Vec::new()),
                    };
                    match found {
                        Ok(hits) => (
                            crate::recall::told(&query, &hits),
                            hits.iter().any(|h| h.channel),
                        ),
                        Err(e) => (
                            format!("Error: the earlier chats could not be searched: {e}"),
                            false,
                        ),
                    }
                }
            };
            if channel {
                self.mark_outside(sid, &id, crate::recall::CHANNEL_SOURCE.to_owned());
            }
            self.resolve(sid, &id, told, true);
        }
    }

    /// Saves the notes the agent asked to keep: each call ran only once you allowed it (see
    /// [`crate::notes::check`]), so what reaches here is what you saw on the card.
    fn run_remember_calls(&mut self, sid: &str) {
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
                .filter(|t| t.name == crate::notes::REMEMBER && t.output.is_none())
                .map(|t| (t.id.clone(), t.args.clone()))
                .collect(),
            _ => return,
        };
        let agent_id = agent.id.clone();
        for (id, args) in calls {
            let made = crate::notes::parse(&args)
                .and_then(|p| crate::notes::make(p, &self.notes, &agent_id, sid));
            let told = match made {
                Ok(note) => {
                    let saved = note.clone();
                    self.save("the note", |db| db.put_note(&saved));
                    let told = format!(
                        "Saved the note “{}”. It is in your instructions from your next message on.",
                        note.title
                    );
                    self.notes.retain(|n| n.id != note.id);
                    self.notes.push(note);
                    told
                }
                Err(why) => why,
            };
            self.resolve(sid, &id, told, true);
        }
    }

    /// Answers the calls of the `process` tool the agent just made, at once: they only look at, or
    /// end, what this chat started in the background.
    fn run_process_calls(&mut self, sid: &str) {
        let calls: Vec<(String, String)> = match self
            .roster
            .owner_of(sid)
            .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
            .and_then(|s| s.messages.last())
        {
            Some(Message::Assistant { tools, .. }) => tools
                .iter()
                .filter(|t| t.name == crate::tools::PROCESS && t.output.is_none())
                .map(|t| (t.id.clone(), t.args.clone()))
                .collect(),
            _ => return,
        };
        for (id, args) in calls {
            let told = self.processes.call(sid, &args);
            self.resolve(sid, &id, told, true);
        }
    }

    /// Where the chat's agent runs commands: the folder chosen for it, else the home folder.
    pub fn workdir_of(&self, sid: &str) -> std::path::PathBuf {
        self.roster
            .owner_of(sid)
            .and_then(|a| a.workdir.clone())
            .map(std::path::PathBuf::from)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| ".".into())
    }

    /// A command ended. Its output goes to the agent, and the next command starts; when none is
    /// left the agent carries on. If you stopped it, the rest do not run and the chat waits for
    /// you.
    pub(crate) fn command_done(&mut self, sid: &str, call: &str, finish: crate::command::Finish) {
        // Stopped meanwhile: the call was answered then, and what comes back now is dropped.
        if self.commands.get(sid).is_none_or(|job| job.call != call) {
            return;
        }
        self.commands.remove(sid);
        match finish {
            crate::command::Finish::Done(text) => {
                self.resolve(sid, call, text, true);
                self.start_next_command(sid);
            }
            crate::command::Finish::Stopped(text) => {
                self.resolve(sid, call, text, false);
                self.close_commands(sid, "Not run: the person stopped the command before it.");
            }
        }
        self.refresh_status_of(sid);
    }

    /// Gives every command still waiting in the chat's last message `why` as its result.
    fn close_commands(&mut self, sid: &str, why: &str) {
        let ids: Vec<String> = match self
            .roster
            .owner_of(sid)
            .and_then(|a| a.sessions.iter().find(|s| s.id == sid))
            .and_then(|s| s.messages.last())
        {
            Some(Message::Assistant { tools, .. }) => tools
                .iter()
                .filter(|t| {
                    (crate::tools::is_job(&t.name) || t.name == crate::tools::DELEGATE)
                        && t.output.is_none()
                        // Held for your go-ahead: it never started, and can still be decided.
                        && t.trip.as_ref().is_none_or(|t| t.state != crate::guard::TripState::Asking)
                })
                .map(|t| t.id.clone())
                .collect(),
            _ => Vec::new(),
        };
        for id in ids {
            self.resolve(sid, &id, why.to_owned(), false);
        }
    }

    /// On start: a command asked for before the app closed did not finish, and must not start now.
    /// It is marked unfinished, so the chat is not left waiting for it. It may have run in part.
    pub(crate) fn settle_interrupted_commands(&mut self) {
        let sessions: Vec<String> = self
            .roster
            .list
            .iter()
            .flat_map(|a| std::iter::once(a).chain(a.subagents.iter()))
            .flat_map(|a| a.sessions.iter().map(|s| s.id.clone()))
            .collect();
        for sid in sessions {
            self.close_commands(
                &sid,
                "Not finished: the app was closed before this command ended. It may not have run, or run only in part.",
            );
        }
    }

    /// Answers with what was chosen and typed.
    pub fn send_answer(&mut self) {
        let text = crate::tools::answer(&self.picks, &self.answer_text.text);
        self.answer(&text);
    }

    pub fn skip_question(&mut self) {
        self.answer(crate::tools::SKIPPED);
    }

    pub fn toggle_pick(&mut self, option: &str) {
        match self.picks.iter().position(|p| p == option) {
            Some(i) => {
                self.picks.remove(i);
            }
            None => self.picks.push(option.to_owned()),
        }
    }

    // ---- the Runs screen

    /// Goes to a screen. Runs is read fresh each time it opens.
    pub fn go(&mut self, route: Route) {
        self.route = route;
        if route == Route::Runs {
            self.reload_runs();
        }
        if route == Route::Workflows {
            self.reload_workflows();
        }
        if route == Route::Schedules {
            self.open_schedules();
        }
        if route == Route::Usage {
            self.open_usage();
        }
    }

    /// Reads the newest runs again, keeping the open one open if it is still there.
    pub fn reload_runs(&mut self) {
        let open = self.runs.get(self.run).map(|r| r.id.clone());
        let mut runs = Vec::new();
        if let Some(db) = &self.store {
            match db.list_runs(RUNS_SHOWN) {
                Ok(list) => runs = list,
                Err(e) => eprintln!("oido: could not read runs: {e}"),
            }
        }
        self.runs = crate::runs::nest(runs);
        let at = open
            .and_then(|id| self.runs.iter().position(|r| r.id == id))
            .unwrap_or(0);
        self.select_run(at);
    }

    /// Opens run `i` at its last model call: the answer it came to. Reloading the open run keeps
    /// the step you were looking at.
    pub fn select_run(&mut self, i: usize) {
        let same = self.runs.get(i).map(|r| &r.id) == self.runs.get(self.run).map(|r| &r.id)
            && !self.steps.is_empty();
        self.run = i;
        self.steps = match (&self.store, self.runs.get(i)) {
            (Some(db), Some(r)) => db.list_steps(&r.id).unwrap_or_else(|e| {
                eprintln!("oido: could not read the run: {e}");
                Vec::new()
            }),
            _ => Vec::new(),
        };
        if !same || self.record >= self.steps.len() {
            self.record = self
                .steps
                .iter()
                .rposition(|s| s.kind == crate::runs::StepKind::Llm)
                .unwrap_or(0);
        }
    }

    /// Opens a run from the chat.
    pub fn open_run(&mut self, id: &str) {
        self.go(Route::Runs);
        if let Some(i) = self.runs.iter().position(|r| r.id == id) {
            self.select_run(i);
        }
    }
}

/// The Runs screen lists this many, newest first.
const RUNS_SHOWN: usize = 200;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::models::ModelRef;
    use crate::runs::{Run, Status, StepKind};
    use crate::testing::TempDb;
    use rune::TextEdit;

    fn user(t: &str) -> Message {
        Message::User(t.into())
    }

    fn reply(t: &str, outcome: Outcome) -> Message {
        Message::reply(t, None, outcome)
    }

    #[test]
    fn the_model_sees_the_chat_since_the_last_divider_with_unanswered_messages_merged() {
        let turns = build_turns(&[
            user("old"),
            reply("old answer", Outcome::Done),
            Message::Divider("Context cleared".into()),
            user("a"),
            reply("A", Outcome::Done),
            user("b"),
            reply("half", Outcome::Stopped),
            user("c"),
            reply("", Outcome::Working),
        ]);
        let shown: Vec<_> = turns.iter().map(|t| (t.role, t.text.as_str())).collect();
        assert_eq!(
            shown,
            vec![
                (Role::User, "a"),
                (Role::Assistant, "A"),
                (Role::User, "b\n\nc"),
            ]
        );
        assert!(build_turns(&[Message::Divider("x".into())]).is_empty());
        assert_eq!(
            build_turns(&[reply("orphan", Outcome::Done), user("q")]).len(),
            1
        );
    }

    #[test]
    fn a_chat_is_named_after_its_first_message() {
        assert_eq!(title_of("  Plan the launch\nmore"), "Plan the launch");
        let long = "x".repeat(60);
        assert_eq!(title_of(&long).chars().count(), TITLE + 1);
    }

    const STREAM: &str = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n\
        data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
        data: {\"choices\":[{\"delta\":{\"content\":\"lo!\"},\"finish_reason\":\"stop\"}]}\n\n\
        data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4,\"prompt_tokens_details\":{\"cached_tokens\":6}}}\n\n\
        data: [DONE]\n\n";

    use crate::testing::app_with_server;

    fn last(app: &App) -> &Message {
        app.current().unwrap().chat().messages.last().unwrap()
    }

    /// A chat whose first reply ran a tool that gave back `output`, with two exchanges after it,
    /// so that result is older than the turns always sent whole.
    fn chat_with_old_result(output: String) -> Vec<Message> {
        let mut ran = reply("Let me look.", Outcome::Done);
        if let Message::Assistant { tools, .. } = &mut ran {
            tools.push(ToolCall {
                name: "shell".into(),
                summary: "cat big.log".into(),
                output: Some(output),
                id: "c1".into(),
                args: r#"{"command":"cat big.log"}"#.into(),
                trip: None,
                outside: None,
            });
        }
        vec![
            user("read the log"),
            ran,
            user("and?"),
            reply("It is long.", Outcome::Done),
            user("go on"),
            reply("Still reading.", Outcome::Done),
        ]
    }

    #[test]
    fn a_chat_near_the_models_limit_sends_old_tool_results_trimmed_and_keeps_them() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(&db, vec![(200, "text/event-stream", STREAM)]);
        app.effort = Effort::Off;
        // About 30k tokens against the server's 32k: past 90%.
        let big = "log line\n".repeat(13_400);
        app.roster.current_mut().unwrap().chat_mut().messages = chat_with_old_result(big.clone());
        app.composer.edit = TextEdit::new("sum it up");
        app.send();

        let request = seen.recv().unwrap();
        assert!(!request.contains("log line"), "the old result is not sent");
        assert!(request.contains("(output removed to save room: 118 kb)"));
        assert!(
            request.contains("cat big.log"),
            "the call stays, so the model knows it ran it"
        );
        let Message::Assistant { stats, outcome, .. } = last(&app) else {
            panic!("a reply");
        };
        assert_eq!(outcome, &Outcome::Done);
        assert!(stats.as_ref().unwrap().trimmed.unwrap() > 25_000);
        let kept = app.current().unwrap().chat().messages.iter().any(|m| {
            matches!(m, Message::Assistant { tools, .. }
                if tools.iter().any(|t| t.output.as_deref() == Some(big.as_str())))
        });
        assert!(kept, "the chat keeps the whole result");
    }

    #[test]
    fn a_call_refused_as_too_long_goes_again_trimmed_and_the_refusal_is_in_the_run() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    400,
                    "application/json",
                    r#"{"error":{"message":"the request exceeds the available context size, try increasing it"}}"#,
                ),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.effort = Effort::Off;
        // Small enough that nothing is trimmed up front: the server's word decides.
        app.roster.current_mut().unwrap().chat_mut().messages =
            chat_with_old_result("x".repeat(4_000));
        app.composer.edit = TextEdit::new("sum it up");
        app.send();

        let first = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        assert!(first.contains(&"x".repeat(4_000)), "sent whole at first");
        assert!(!second.contains(&"x".repeat(4_000)));
        assert!(second.contains("(output removed to save room: 4 kb)"));

        let Message::Assistant { text, outcome, .. } = last(&app) else {
            panic!("a reply");
        };
        assert_eq!((text.as_str(), outcome), ("Hello!", &Outcome::Done));
        app.go(Route::Runs);
        assert_eq!(app.runs[0].status, Status::Ok);
        assert_eq!(app.runs[0].calls, 2);
        let kinds: Vec<_> = app.steps.iter().map(|s| s.kind).collect();
        assert!(
            kinds.ends_with(&[StepKind::Llm, StepKind::Error, StepKind::Llm]),
            "{kinds:?}"
        );
    }

    /// `n` exchanges of yours and the agent's, each of yours `size` bytes, numbered from 1.
    fn long_talk(n: usize, size: usize) -> Vec<Message> {
        (1..=n)
            .flat_map(|i| {
                [
                    user(&format!("message {i}: {}", "w".repeat(size))),
                    reply(&format!("answer {i}"), Outcome::Done),
                ]
            })
            .collect()
    }

    fn summaries(app: &App) -> Vec<(String, usize)> {
        app.current()
            .unwrap()
            .chat()
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Summary { text, keeps, .. } => Some((text.clone(), *keeps)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_chat_too_long_even_trimmed_is_summarized_first_and_carries_on_in_the_same_run() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    crate::testing::EVENTS,
                    crate::testing::text_stream("They talked about w."),
                ),
                (200, crate::testing::EVENTS, STREAM),
            ],
        );
        app.effort = Effort::Off;
        // About 36k tokens of plain words against the server's 32k: nothing to trim.
        app.roster.current_mut().unwrap().chat_mut().messages = long_talk(6, 24_000);
        app.composer.edit = TextEdit::new("so?");
        app.send();

        let asked = seen.recv().unwrap();
        assert!(
            asked.contains("you condense a conversation"),
            "the summary call first"
        );
        assert!(asked.contains("message 1:") && !asked.contains("so?"));
        let sent = seen.recv().unwrap();
        assert!(sent.contains("a summary of the earlier part of this conversation"));
        assert!(sent.contains("they talked about w."));
        assert!(!sent.contains("message 1:"), "what it covers is not sent");
        assert!(
            sent.contains("message 6:") && sent.contains("so?"),
            "the latest go whole"
        );

        assert_eq!(
            summaries(&app),
            vec![("They talked about w.".to_owned(), 4)]
        );
        let Message::Assistant { text, outcome, .. } = last(&app) else {
            panic!("a reply");
        };
        assert_eq!((text.as_str(), outcome), ("Hello!", &Outcome::Done));
        assert_eq!(app.current().unwrap().status, AgentStatus::Idle);
        assert!(!app.busy());

        app.go(Route::Runs);
        assert_eq!(app.runs.len(), 1, "one run");
        assert_eq!(app.runs[0].status, Status::Ok);
        let calls: Vec<&str> = app
            .steps
            .iter()
            .filter(|s| s.kind == StepKind::Llm)
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(calls, [crate::window::SUMMARY_STEP, ""]);
        let rows = app.store.as_ref().unwrap().usage(None).unwrap();
        assert!(
            rows.iter()
                .any(|r| r.source == crate::usage::Source::Compaction && r.totals.calls == 1),
            "counted apart: {rows:?}"
        );

        drop(app);
        let app = db.open();
        let chat = app.roster.owner_of(&app.roster.list[0].sessions[0].id);
        assert!(chat.is_some());
        let kept = app.roster.list.iter().flat_map(|a| &a.sessions).any(|s| {
            s.messages
                .iter()
                .any(|m| matches!(m, Message::Summary { keeps: 4, .. }))
        });
        assert!(kept, "the summary is saved");
    }

    #[test]
    fn a_call_refused_even_trimmed_is_summarized_and_goes_again() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    400,
                    "application/json",
                    r#"{"error":{"message":"prompt is too long"}}"#,
                ),
                (
                    200,
                    crate::testing::EVENTS,
                    crate::testing::text_stream("Short."),
                ),
                (200, crate::testing::EVENTS, STREAM),
            ],
        );
        app.effort = Effort::Off;
        app.roster.current_mut().unwrap().chat_mut().messages = long_talk(3, 10);
        app.composer.edit = TextEdit::new("now");
        app.send();

        let first = seen.recv().unwrap();
        let summary = seen.recv().unwrap();
        let again = seen.recv().unwrap();
        assert!(first.contains("message 1:"));
        assert!(summary.contains("you condense a conversation"));
        assert!(!again.contains("message 1:") && again.contains("short."));
        assert_eq!(summaries(&app), vec![("Short.".to_owned(), 4)]);
        let Message::Assistant { text, outcome, .. } = last(&app) else {
            panic!("a reply");
        };
        assert_eq!((text.as_str(), outcome), ("Hello!", &Outcome::Done));
        let working = app.current().unwrap().chat().messages.iter().any(|m| {
            matches!(
                m,
                Message::Assistant {
                    outcome: Outcome::Working,
                    ..
                }
            )
        });
        assert!(!working, "the refused reply was put aside");
        app.go(Route::Runs);
        assert_eq!((app.runs.len(), app.runs[0].status), (1, Status::Ok));
        let kinds: Vec<_> = app.steps.iter().map(|s| s.kind).collect();
        assert!(
            kinds.ends_with(&[StepKind::Llm, StepKind::Error, StepKind::Llm, StepKind::Llm]),
            "{kinds:?}"
        );
    }

    #[test]
    fn a_summary_that_fails_fails_the_reply_saying_why() {
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(
            &db,
            vec![(500, "application/json", r#"{"error":{"message":"down"}}"#)],
        );
        app.roster.current_mut().unwrap().chat_mut().messages = long_talk(6, 24_000);
        app.composer.edit = TextEdit::new("so?");
        app.send();
        let Message::Assistant { outcome, .. } = last(&app) else {
            panic!("a reply");
        };
        assert!(
            matches!(outcome, Outcome::Failed(why) if why.starts_with("Could not summarize")),
            "{outcome:?}"
        );
        assert!(summaries(&app).is_empty());
        assert_eq!(app.current().unwrap().status, AgentStatus::Idle);
        assert!(!app.busy());
    }

    #[test]
    fn one_message_too_big_for_the_model_fails_before_it_is_sent_with_the_sizes() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(&db, vec![]);
        app.composer.edit = TextEdit::new("w".repeat(160_000));
        app.send();
        let Message::Assistant { outcome, .. } = last(&app) else {
            panic!("a reply");
        };
        assert!(
            matches!(outcome, Outcome::Failed(why) if why.contains("would be sent about 4") && why.contains("tokens and takes 32.8k")),
            "{outcome:?}"
        );
        assert!(seen.try_recv().is_err(), "nothing was sent");
    }

    #[test]
    fn a_refusal_with_nothing_to_trim_fails_as_before() {
        let db = TempDb::new();
        let (mut app, _seen) = app_with_server(
            &db,
            vec![(
                400,
                "application/json",
                r#"{"error":{"message":"maximum context length exceeded"}}"#,
            )],
        );
        app.composer.edit = TextEdit::new("hi");
        app.send();
        let Message::Assistant { outcome, .. } = last(&app) else {
            panic!("a reply");
        };
        assert!(matches!(outcome, Outcome::Failed(why) if why.contains("too long")));
        assert!(summaries(&app).is_empty(), "nothing to summarize either");
    }

    #[test]
    fn sorting_on_without_typesafe_connected_starts_the_run_at_once_as_before() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(&db, vec![(200, "text/event-stream", STREAM)]);
        app.route_bulk = true;
        app.composer.edit = TextEdit::new("list my mail");
        app.send();
        assert!(app.routing.is_empty() && app.bulk.is_empty());
        let request = seen.recv().unwrap();
        assert!(request.contains("list my mail") && !request.contains("This task reads many"));
    }

    #[test]
    fn a_message_starts_a_run_and_the_streamed_reply_is_written_saved_and_recorded() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(&db, vec![(200, "text/event-stream", STREAM)]);
        app.effort = Effort::Off;
        app.composer.edit = TextEdit::new("hi there");
        // Every agent is offered `delegate`, for its helper at least; this one has no team.
        app.roster.current_mut().unwrap().subagents.clear();
        app.send();

        let request = seen.recv().unwrap();
        assert!(
            request.starts_with("post /v1/chat/completions "),
            "{request}"
        );
        assert!(request.contains("authorization: bearer sk-box"));
        assert!(request.contains("\"stream\":true") && request.contains("hi there"));
        assert!(
            request.contains("\"tools\"") && request.contains("\"helper\""),
            "the built-in tools, and delegate offering the helper without a team"
        );

        let Message::Assistant {
            text,
            outcome,
            run,
            stats,
            thought_secs,
            ..
        } = last(&app)
        else {
            panic!("a reply");
        };
        assert_eq!((text.as_str(), outcome), ("Hello!", &Outcome::Done));
        assert!(run.is_some() && thought_secs.is_some());
        assert_eq!(stats.as_ref().unwrap().tokens, 4);
        assert_eq!(
            stats.as_ref().unwrap().context,
            Some(13),
            "all 9 sent and the 4 written"
        );
        assert_eq!(
            app.chat_fill(app.current().unwrap()),
            Some(crate::window::Fill {
                used: 13,
                limit: Some(crate::testing::SERVER_CONTEXT)
            }),
            "against what the server runs with"
        );
        assert!(!app.busy() && app.live.is_empty());
        assert_eq!(app.current().unwrap().status, AgentStatus::Idle);

        app.go(Route::Runs);
        assert_eq!(app.runs.len(), 1);
        let r = &app.runs[0];
        assert_eq!(
            (r.status, r.input_tokens, r.output_tokens),
            (Status::Ok, Some(9), Some(4))
        );
        assert_eq!(r.model, ModelRef::new("llama-server:box", "llama-3.3-70b"));
        let kinds: Vec<_> = app.steps.iter().map(|s| s.kind).collect();
        use StepKind::{Context, Llm, System, Tools, User};
        assert_eq!(kinds, [System, Context, Tools, User, Llm]);
        assert!(
            app.steps[1]
                .output
                .as_deref()
                .unwrap()
                .contains("## Context"),
            "the record shows what it was told about the moment"
        );
        assert_eq!(app.record, 4, "opened at the model's answer");
        let call = &app.steps[4];
        assert_eq!(call.output.as_deref(), Some("Hello!"));
        assert_eq!(call.reasoning.as_deref(), Some("hmm"));
        let sent = call.input.as_deref().unwrap();
        assert!(sent.ends_with("[user]\nhi there"), "{sent}");
        assert!(!sent.contains("[system]"), "the brief is a step of its own");
        assert!(call.first_ms.is_some() && call.at_ms.is_some());
        assert_eq!(r.title, "hi there");
        drop(app);

        // After a restart the chat has the reply, with its thinking, and the run is still listed.
        let mut app = db.open();
        assert!(
            matches!(last(&app), Message::Assistant { text, thinking, outcome: Outcome::Done, .. } if text == "Hello!" && thinking == "hmm")
        );
        app.go(Route::Runs);
        assert_eq!(app.runs.len(), 1);

        // The call is counted on the Usage screen, cache and all, and in the chat's total.
        app.go(Route::Usage);
        let rows = &app.usage.rows;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].source, crate::usage::Source::Chat);
        assert_eq!(
            rows[0].model,
            ModelRef::new("llama-server:box", "llama-3.3-70b")
        );
        let t = rows[0].totals;
        assert_eq!((t.calls, t.input, t.output, t.cache_read), (1, 9, 4, 6));
        assert_eq!(t.first_ms_count, 1);
        let sid = app.current().unwrap().chat().id.clone();
        let chat = app.store.as_ref().unwrap().session_usage(&sid).unwrap();
        assert_eq!(chat.len(), 1);
        assert_eq!((chat[0].1.input, chat[0].1.cache_read), (9, 6));
        // The header has a total after a restart.
        let (t, cost) = app.chat_spend(&sid).unwrap();
        assert_eq!(t.tokens(), 13);
        assert!(cost.unknown(), "a local model has no price");
    }

    #[test]
    fn a_key_the_provider_rejects_fails_the_reply_with_a_reason_and_retry_asks_again() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (401, "application/json", "{}"),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.composer.edit = TextEdit::new("hello");
        app.send();
        let _ = seen.recv().unwrap();
        let Message::Assistant {
            outcome: Outcome::Failed(why),
            ..
        } = last(&app)
        else {
            panic!("failed");
        };
        assert!(why.contains("Box did not accept the key"), "{why}");
        app.go(Route::Runs);
        assert_eq!(app.runs[0].status, Status::Error);
        assert_eq!(app.steps.last().unwrap().kind, StepKind::Error);

        let before = app.current().unwrap().chat().messages.len();
        app.retry();
        assert!(matches!(
            last(&app),
            Message::Assistant {
                outcome: Outcome::Done,
                ..
            }
        ));
        assert_eq!(
            app.current().unwrap().chat().messages.len(),
            before,
            "the failed reply was replaced, not kept beside the new one"
        );
        drop(app);
        let app = db.open();
        assert!(matches!(
            last(&app),
            Message::Assistant {
                outcome: Outcome::Done,
                ..
            }
        ));
    }

    #[test]
    fn a_rewritten_message_replaces_the_old_one_and_what_followed_and_survives_a_restart() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, "text/event-stream", STREAM),
                (200, "text/event-stream", STREAM),
            ],
        );
        let base = app.current().unwrap().chat().messages.len();
        app.composer.edit = TextEdit::new("first");
        app.send();
        let _ = seen.recv().unwrap();
        app.composer.edit = TextEdit::new("second");
        app.send();
        let _ = seen.recv().unwrap();
        assert_eq!(app.current().unwrap().chat().messages.len(), base + 4);

        // A draft is set aside while the first message is rewritten, and back when it is dropped.
        app.composer.edit = TextEdit::new("half a thought");
        app.edit_message(base);
        assert_eq!(app.composer.edit.text, "first");
        assert_eq!(app.composer.editing(), Some(base));
        app.cancel_edit();
        assert_eq!(app.composer.edit.text, "half a thought");
        assert_eq!(
            app.current().unwrap().chat().messages.len(),
            base + 4,
            "nothing lost"
        );

        app.composer.edit = TextEdit::new("");
        app.edit_message(base);
        app.composer.edit = TextEdit::new("first, reworded");
        app.composer.attachments.clear();
        app.send();
        let messages = &app.current().unwrap().chat().messages;
        assert_eq!(messages.len(), base + 2, "the old turns after it are gone");
        assert!(matches!(&messages[base], Message::User(p) if p.text == "first, reworded"));
        assert_eq!(app.composer.editing(), None);
        drop(app);
        let app = db.open();
        let saved = &app.current().unwrap().chat().messages;
        assert!(matches!(&saved[base], Message::User(p) if p.text == "first, reworded"));
        assert_eq!(saved.len(), base + 2, "the removed turns stay removed");
    }

    #[test]
    fn a_provider_with_no_saved_sign_in_says_so_without_asking() {
        let mut app = crate::testing::samples();
        crate::testing::ready(&mut app);
        app.composer.edit = TextEdit::new("hello");
        app.send();
        let Message::Assistant {
            outcome: Outcome::Failed(why),
            ..
        } = last(&app)
        else {
            panic!("failed");
        };
        assert!(why.contains("no saved sign-in"), "{why}");
    }

    #[test]
    fn thinking_streams_into_the_reply_up_to_a_limit() {
        let db = TempDb::new();
        let (mut app, _) = app_with_server(&db, vec![]);
        let agent = app.current().unwrap();
        let (sid, agent_id) = (agent.chat().id.clone(), agent.id.clone());
        let model = ModelRef::new("llama-server:box", "llama-3.3-70b");
        app.roster
            .current_mut()
            .unwrap()
            .chat_mut()
            .messages
            .push(Message::reply("", Some("run-1".into()), Outcome::Working));
        app.live
            .insert(sid.clone(), Live::new("run-1", &agent_id, model));
        let thinking = |app: &App| match last(app) {
            Message::Assistant { thinking, .. } => thinking.clone(),
            _ => String::new(),
        };

        app.apply(&sid, "run-1", vec![Event::Reasoning("Read the ".into())]);
        app.apply(&sid, "run-1", vec![Event::Reasoning("notes.".into())]);
        assert_eq!(thinking(&app), "Read the notes.");

        let long = "x".repeat(THINKING_LIMIT);
        app.apply(&sid, "run-1", vec![Event::Reasoning(long.clone())]);
        app.apply(&sid, "run-1", vec![Event::Reasoning(long)]);
        let kept = thinking(&app);
        assert!(kept.ends_with("\n\n…"), "it says where it stopped");
        assert!(
            kept.len() <= THINKING_LIMIT + "\n\n…".len(),
            "{}",
            kept.len()
        );
    }

    #[test]
    fn stopping_keeps_what_was_written_and_a_late_ending_changes_nothing() {
        let db = TempDb::new();
        let (mut app, _) = app_with_server(&db, vec![]);
        let agent = app.current().unwrap();
        let (sid, agent_id) = (agent.chat().id.clone(), agent.id.clone());
        let model = ModelRef::new("llama-server:box", "llama-3.3-70b");
        let run = Run::new("run-1", &agent_id, "Atlas", &sid, model.clone());
        app.save("the run", |db| db.start_run(&run));
        app.traces.insert(sid.clone(), crate::runs::Trace::new(run));
        app.roster
            .current_mut()
            .unwrap()
            .chat_mut()
            .messages
            .push(Message::reply("", Some("run-1".into()), Outcome::Working));
        app.live
            .insert(sid.clone(), Live::new("run-1", &agent_id, model));
        assert!(app.busy());
        app.apply(&sid, "run-1", vec![Event::Text("Part".into())]);
        app.apply(&sid, "other-run", vec![Event::Text("IGNORED".into())]);
        app.stop();
        assert!(!app.busy());
        assert!(
            matches!(last(&app), Message::Assistant { text, outcome: Outcome::Stopped, .. } if text == "Part")
        );

        app.settle(&sid, "run-1", Ok(()));
        app.apply(&sid, "run-1", vec![Event::Text("late".into())]);
        assert!(
            matches!(last(&app), Message::Assistant { text, outcome: Outcome::Stopped, .. } if text == "Part")
        );
        app.go(Route::Runs);
        assert_eq!(app.runs[0].status, Status::Cancelled);
    }

    /// An app whose open chat has a reply being written (run `r`), and that chat's id.
    fn writing(db: &TempDb) -> (App, String) {
        let (mut app, _) = app_with_server(db, vec![]);
        let sid = app.current().unwrap().chat().id.clone();
        let agent_id = app.current().unwrap().id.clone();
        let model = ModelRef::new("llama-server:box", "llama-3.3-70b");
        app.live
            .insert(sid.clone(), Live::new("r", &agent_id, model));
        (app, sid)
    }

    #[test]
    fn a_message_sent_while_a_reply_is_written_waits_and_goes_when_it_ends() {
        let db = TempDb::new();
        let (mut app, sid) = writing(&db);
        let before = app.current().unwrap().chat().messages.len();
        app.composer.edit = TextEdit::new("another");
        app.send();
        assert_eq!(
            app.current().unwrap().chat().messages.len(),
            before,
            "nothing goes yet"
        );
        assert!(app.composer.edit.text.is_empty());
        app.composer.edit = TextEdit::new("and more");
        app.send();
        assert_eq!(
            app.queued_here()
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>(),
            ["another", "and more"],
            "a second message waits beside the first"
        );

        app.settle(&sid, "r", Ok(()));
        assert!(app.queued.is_empty());
        assert!(
            app.current()
                .unwrap()
                .chat()
                .messages
                .contains(&Message::User("another\n\nand more".into()))
        );
    }

    #[test]
    fn stopping_the_reply_brings_the_waiting_message_back_to_the_box() {
        let db = TempDb::new();
        let (mut app, _) = writing(&db);
        let before = app.current().unwrap().chat().messages.len();
        app.composer.edit = TextEdit::new("later");
        app.send();
        app.stop();
        assert_eq!(app.composer.edit.text, "later");
        assert!(app.queued.is_empty());
        assert!(
            !app.current().unwrap().chat().messages[before..]
                .iter()
                .any(|m| matches!(m, Message::User(_))),
            "and it was not sent"
        );
    }

    #[test]
    fn tool_calls_and_their_answers_go_back_to_the_model_and_sample_calls_do_not() {
        let asked = Message::Assistant {
            text: "Let me check.".into(),
            thinking: String::new(),
            thought_secs: None,
            tools: vec![
                ToolCall {
                    name: "ask_user_question".into(),
                    summary: "Q?".into(),
                    output: Some("Blue".into()),
                    id: "c1".into(),
                    args: "{}".into(),
                    trip: None,
                    outside: None,
                },
                ToolCall {
                    name: "storage.read".into(),
                    summary: "sample".into(),
                    ..Default::default()
                },
            ],
            approval: None,
            stats: None,
            run: None,
            outcome: Outcome::Done,
        };
        let turns = build_turns(&[user("hi"), asked, user("thanks")]);
        let roles: Vec<_> = turns.iter().map(|t| t.role).collect();
        assert_eq!(roles, [Role::User, Role::Assistant, Role::Tool, Role::User]);
        assert_eq!(
            turns[1].calls.len(),
            1,
            "the sample call has no id and is left out"
        );
        assert_eq!(turns[2].call_id.as_deref(), Some("c1"));
        assert_eq!(turns[2].text, "Blue");
    }

    const ASK_STREAM: &str = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"ask_user_question","arguments":"{\"question\":\"Which colour?\","}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"options\":[\"Red\",\"Blue\"]}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;

    #[test]
    fn the_agent_can_ask_a_question_wait_for_the_answer_and_carry_on_in_a_new_run() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, "text/event-stream", ASK_STREAM),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![crate::tools::ASK.into()];
        app.composer.edit = TextEdit::new("paint it");
        app.send();
        let first = seen.recv().unwrap();
        assert!(
            first.contains("ask_user_question") && first.contains("\"tools\""),
            "offered the tool"
        );

        let Message::Assistant { tools, outcome, .. } = last(&app) else {
            panic!("a reply");
        };
        assert_eq!(outcome, &Outcome::Done);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].summary, "Which colour?");
        assert!(tools[0].output.is_none());
        assert!(app.awaiting_answer() && !app.busy());

        app.composer.edit = TextEdit::new("anything");
        app.send();
        assert_eq!(
            app.queued_here().first().map(|p| p.text.as_str()),
            Some("anything"),
            "a message written meanwhile waits, and is not sent before the question is answered"
        );
        assert!(app.composer.edit.text.is_empty());
        app.unqueue();
        assert_eq!(app.composer.edit.text, "anything");

        app.answer("Blue");
        let second = seen.recv().unwrap();
        assert!(
            second.contains("\"role\":\"tool\"")
                && second.contains("call_1")
                && second.contains("blue"),
            "{second}"
        );
        assert!(!app.awaiting_answer());
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));

        app.go(Route::Runs);
        assert_eq!(
            app.runs.len(),
            2,
            "the question and the carrying on are two runs"
        );
        let carried = &app.steps;
        let answer = carried.iter().find(|s| s.kind == StepKind::User).unwrap();
        assert_eq!(answer.name, "Answer to your question");
        assert_eq!(answer.output.as_deref(), Some("Blue"));
        app.select_run(1);
        let call = app.steps.iter().find(|s| s.kind == StepKind::Llm).unwrap();
        assert!(
            call.output
                .as_deref()
                .unwrap()
                .contains("[tool call] ask_user_question")
        );
        drop(app);

        let app = db.open();
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));
    }

    #[test]
    fn a_skipped_question_tells_the_model_so_and_a_question_survives_a_restart() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, "text/event-stream", ASK_STREAM),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![crate::tools::ASK.into()];
        app.composer.edit = TextEdit::new("paint it");
        app.send();
        let _ = seen.recv().unwrap();
        drop(app);

        let mut app = db.open();
        assert!(
            app.awaiting_answer(),
            "the question is still waiting after a restart"
        );
        app.skip_question();
        let second = seen.recv().unwrap();
        assert!(second.contains("skipped this question"), "{second}");
        assert!(!app.awaiting_answer());
    }

    /// A stream in which the model asks to run `command`.
    fn shell_stream(command: &str) -> &'static str {
        let args = serde_json::json!({"command": command, "reason": "test"}).to_string();
        let chunk = serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "sh1", "function": {"name": "shell", "arguments": args}}]}, "finish_reason": "tool_calls"}]});
        Box::leak(format!("data: {chunk}\n\ndata: [DONE]\n\n").into_boxed_str())
    }

    fn marker() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("oido-shell-test-{}", uuid::Uuid::new_v4()))
    }

    #[cfg(unix)]
    #[test]
    fn a_command_runs_as_soon_as_it_is_asked_for_and_its_output_goes_back_to_the_model() {
        let file = marker();
        let command = format!("echo ran-it > {}; echo done-out", file.display());
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, "text/event-stream", shell_stream(&command)),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        app.composer.edit = TextEdit::new("do it");
        app.send();
        let first = seen.recv().unwrap();
        assert!(first.contains("\"name\":\"shell\""), "offered the tool");

        assert_eq!(
            std::fs::read_to_string(&file).unwrap().trim(),
            "ran-it",
            "it ran without being asked twice"
        );
        let second = seen.recv().unwrap();
        assert!(
            second.contains("sh1")
                && second.contains("exit code: 0")
                && second.contains("done-out"),
            "{second}"
        );
        assert!(!app.awaiting_answer() && app.commands.is_empty() && !app.busy());
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));

        app.go(Route::Runs);
        assert_eq!(
            app.runs.len(),
            1,
            "the command and the carrying on are one run"
        );
        let kinds: Vec<_> = app.steps.iter().map(|s| s.kind).collect();
        use StepKind::{Llm, Tool, Tools, User};
        assert_eq!(kinds[kinds.len() - 5..], [Tools, User, Llm, Tool, Llm]);
        let result = app.steps.iter().find(|s| s.kind == Tool).unwrap();
        assert_eq!(result.name, "shell");
        assert!(result.input.as_deref().unwrap().contains("sh1") || result.input.is_some());
        assert!(result.output.as_deref().unwrap().contains("done-out"));
        assert!(result.duration_ms.is_some() && result.at_ms.is_some());
        assert_eq!(
            (app.runs[0].calls, app.runs[0].tools, app.runs[0].status),
            (2, 1, Status::Ok)
        );
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn stopping_frees_the_chat_at_once_and_what_a_stuck_job_brings_back_later_is_dropped() {
        use crate::testing::{ask_for, result_of};
        let db = TempDb::new();
        let (mut app, _) = app_with_server(&db, vec![]);
        let sid = ask_for(&mut app, crate::web::NAME, "c1", "{}");
        let stuck = app.track(&sid, "c1");
        assert!(app.busy());

        app.stop();
        assert!(stuck.load(Ordering::Relaxed), "the job is asked to end");
        assert!(
            !app.busy() && app.commands.is_empty(),
            "no waiting for it to notice"
        );
        let told = result_of(&app, "c1").unwrap();
        assert!(told.contains("stopped"), "{told}");

        // The next job in the chat is running when the stuck one finally comes back.
        let next = app.track(&sid, "c2");
        app.command_done(&sid, "c1", crate::command::Finish::Done("late page".into()));
        assert!(app.commands.contains_key(&sid), "the new job is untouched");
        assert!(!next.load(Ordering::Relaxed));
        assert_eq!(
            result_of(&app, "c1").unwrap(),
            told,
            "the late page is dropped"
        );
    }

    #[test]
    fn an_agent_is_working_for_as_long_as_a_job_it_started_runs_and_idle_once_it_is_stopped() {
        use crate::testing::ask_for;
        let db = TempDb::new();
        let (mut app, _) = app_with_server(&db, vec![]);
        let sid = ask_for(&mut app, "shell", "c1", r#"{"command":"true"}"#);
        let agent_id = app.current().unwrap().id.clone();
        let model = ModelRef::new("llama-server:box", "llama-3.3-70b");
        app.live
            .insert(sid.clone(), Live::new("run-1", &agent_id, model));
        app.roster.agent_mut(&agent_id).unwrap().status = AgentStatus::Running;
        // A job of the chat is still out when the reply that asked for another one ends.
        app.track(&sid, "other");

        app.settle(&sid, "run-1", Ok(()));
        assert_eq!(
            app.current().unwrap().status,
            AgentStatus::Running,
            "the reply is over, but the agent is still at work"
        );

        app.command_done(&sid, "other", crate::command::Finish::Stopped("no".into()));
        assert_eq!(app.current().unwrap().status, AgentStatus::Idle);
    }

    fn call_as(id: &str, name: &str, args: serde_json::Value) -> &'static str {
        let chunk = serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "function": {"name": name, "arguments": args.to_string()}}]}, "finish_reason": "tool_calls"}]});
        Box::leak(format!("data: {chunk}\n\ndata: [DONE]\n\n").into_boxed_str())
    }

    #[cfg(unix)]
    #[test]
    fn a_background_command_starts_at_once_is_followed_with_the_process_tool_and_ends_with_stop() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    call_as(
                        "b1",
                        "shell",
                        serde_json::json!({"command": "echo up; sleep 60", "background": true}),
                    ),
                ),
                (
                    200,
                    "text/event-stream",
                    call_as("p1", "process", serde_json::json!({"action": "list"})),
                ),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.composer.edit = TextEdit::new("start the server");
        app.send();
        let sid = app.current().unwrap().chat().id.clone();
        let first = seen.recv().unwrap();
        assert!(
            first.contains("\"name\":\"process\"") && first.contains("\"background\""),
            "both are offered"
        );
        let second = seen.recv().unwrap();
        assert!(
            second.contains("started in the background as bg1"),
            "{second}"
        );
        let third = seen.recv().unwrap();
        assert!(third.contains("bg1 running: echo up; sleep 60"), "{third}");

        assert_eq!(app.processes.running_in(&sid), 1, "it runs on");
        assert_eq!(
            app.background_running(app.current().unwrap()),
            1,
            "and shows"
        );
        assert_eq!(
            app.current().unwrap().status,
            AgentStatus::Idle,
            "the turn is over; the screen marks the process, not a turn"
        );
        assert!(!app.busy(), "the chat did not wait for it");
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));

        app.stop();
        assert_eq!(app.processes.running_in(&sid), 0, "Stop ends it too");
        assert_eq!(app.background_running(app.current().unwrap()), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_registered_mcp_server_gives_an_agent_its_tools_and_a_call_runs_at_once() {
        let script =
            std::env::temp_dir().join(format!("oido-mcp-test-{}.sh", uuid::Uuid::new_v4()));
        std::fs::write(&script, crate::mcp::client::tests::fake_script()).unwrap();
        let tool = "mcp__fake_server__echo";
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    call_stream(tool, serde_json::json!({"text": "ping"})),
                ),
                (200, "text/event-stream", STREAM),
            ],
        );

        // Adding a program runs it, so the first press only asks; the second registers it.
        app.mcp_set_kind(crate::mcp::Kind::Local);
        app.mcp.form.name = TextEdit::new("Fake server");
        app.mcp.form.command = TextEdit::new("sh");
        app.mcp.form.args = TextEdit::new(script.display().to_string());
        app.mcp_add();
        assert!(app.mcp.confirming && app.mcp.servers.is_empty());
        assert!(app.mcp.command_line().starts_with("sh /"));
        app.mcp_add();
        assert!(!app.mcp.confirming && app.mcp.servers.len() == 1);
        let server = app.mcp.servers[0].clone();
        assert_eq!(
            server.status,
            crate::mcp::Status::Reachable,
            "{}",
            server.detail
        );
        assert_eq!(app.all_tools().iter().filter(|t| t.name == tool).count(), 1);

        // It is saved: a new launch has the server and its tools without reaching it.
        let relaunched = db.open();
        assert_eq!(relaunched.mcp.servers.len(), 1);
        assert_eq!(relaunched.mcp.servers[0].tools.len(), 1);

        // The agent has to be given the tool; with it, the model's call runs and is answered.
        app.roster.current_mut().unwrap().tools = vec![tool.into()];
        app.composer.edit = TextEdit::new("ping it");
        app.send();
        let first = seen.recv().unwrap();
        assert!(
            first.contains(&format!("\"name\":\"{tool}\"")),
            "offered: {first}"
        );
        let second = seen.recv().unwrap();
        assert!(second.contains("f1") && second.contains("pong"), "{second}");
        assert!(!app.awaiting_answer() && app.commands.is_empty() && !app.busy());
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));

        // Turned off, its tools are not offered; removed, it is gone for good.
        app.mcp_toggle(&server.id);
        assert!(app.all_tools().iter().all(|t| t.name != tool));
        app.mcp_remove(&server.id);
        assert!(app.mcp.servers.is_empty() && db.open().mcp.servers.is_empty());
        let _ = std::fs::remove_file(script);
    }

    #[test]
    fn a_call_with_no_command_runs_nothing_and_says_so() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, "text/event-stream", shell_stream("   ")),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        app.composer.edit = TextEdit::new("do it");
        app.send();
        let _ = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        assert!(second.contains("no command was given"), "{second}");
    }

    #[test]
    fn a_reply_that_only_calls_made_up_tools_carries_on_with_the_error() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    call_stream("ls -la /tmp", serde_json::json!({})),
                ),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        app.composer.edit = TextEdit::new("look");
        app.send();
        let _ = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        assert!(
            second.contains("there is no tool called ls -la /tmp"),
            "{second}"
        );
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));
    }

    #[test]
    fn a_tool_the_app_has_but_this_agent_was_not_offered_is_refused() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    call_stream(crate::connector::NAME, serde_json::json!({})),
                ),
                (200, "text/event-stream", STREAM),
            ],
        );
        assert!(app.tool_known(crate::connector::NAME), "the app has it");
        app.roster.current_mut().unwrap().tools = vec![crate::tools::SHELL.into()];
        app.composer.edit = TextEdit::new("open the page");
        app.send();
        let _ = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        let refusal = format!("there is no tool called {}", crate::connector::NAME);
        assert!(second.contains(&refusal), "{second}");
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));
    }

    #[test]
    fn a_command_still_waiting_when_the_app_closed_is_marked_not_run_and_never_started() {
        let db = TempDb::new();
        let mut app = db.open_with_samples();
        let pending = Message::Assistant {
            text: "Running it.".into(),
            thinking: String::new(),
            thought_secs: None,
            tools: vec![ToolCall {
                name: "shell".into(),
                summary: "touch x".into(),
                output: None,
                id: "c1".into(),
                args: r#"{"command":"touch x"}"#.into(),
                trip: None,
                outside: None,
            }],
            approval: None,
            stats: None,
            run: None,
            outcome: Outcome::Done,
        };
        let sid = {
            let agent = app.roster.current_mut().unwrap();
            agent.chat_mut().messages.push(pending.clone());
            agent.chat().id.clone()
        };
        let seq = app.current().unwrap().chat().messages.len() - 1;
        app.save("the reply", |db| db.put_message(&sid, seq, &pending));
        drop(app);

        let app = db.open();
        assert!(!app.awaiting_answer(), "the chat is not left waiting");
        let Message::Assistant { tools, .. } = last(&app) else {
            panic!("the reply");
        };
        assert!(
            tools[0]
                .output
                .as_deref()
                .unwrap()
                .contains("app was closed")
        );
        assert!(app.commands.is_empty());
    }

    #[test]
    fn every_agent_is_offered_the_built_in_tools_without_choosing_them() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(&db, vec![(200, "text/event-stream", STREAM)]);
        app.roster.current_mut().unwrap().tools = Vec::new();
        app.composer.edit = TextEdit::new("hi");
        app.send();
        let request = seen.recv().unwrap();
        for tool in ["ask_user_question", "\"shell\"", "web_fetch", "read_file"] {
            assert!(request.contains(tool), "{tool} is offered");
        }
        assert!(
            !request.contains("\"name\":\"typesafe_"),
            "TypeSafe's are still chosen"
        );
        for tool in [
            crate::schedule::tool::NAME,
            crate::mcp::tool::NAME,
            crate::agent_tool::NAME,
            crate::tools::SCRIPT,
        ] {
            assert!(
                request.contains(&format!("\"name\":\"{tool}\"")),
                "{tool} is every agent's"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_command_runs_in_the_agents_chosen_folder_and_says_so_if_it_is_gone() {
        let folder = std::env::temp_dir().join(format!("oido-wd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, "text/event-stream", shell_stream("pwd")),
                (200, "text/event-stream", STREAM),
                (200, "text/event-stream", shell_stream("pwd")),
                (200, "text/event-stream", STREAM),
            ],
        );
        let agent = app.roster.current_mut().unwrap();
        agent.tools = vec![crate::tools::SHELL.into()];
        agent.workdir = Some(folder.to_string_lossy().into_owned());
        app.composer.edit = TextEdit::new("where am i");
        app.send();
        let _ = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        let name = folder.file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(second.contains(&name), "ran in the chosen folder: {second}");

        std::fs::remove_dir_all(&folder).unwrap();
        app.composer.edit = TextEdit::new("again");
        app.send();
        let _ = seen.recv().unwrap();
        let third = seen.recv().unwrap();
        assert!(third.contains("does not exist, so nothing ran"), "{third}");
    }

    /// A stream in which the model calls the tool `name` with `args`.
    fn call_stream(name: &str, args: serde_json::Value) -> &'static str {
        let chunk = serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "f1", "function": {"name": name, "arguments": args.to_string()}}]}, "finish_reason": "tool_calls"}]});
        Box::leak(format!("data: {chunk}\n\ndata: [DONE]\n\n").into_boxed_str())
    }

    fn temp_folder() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("oido-ft-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn a_skill_is_offered_by_its_description_and_its_instructions_go_back_when_read() {
        let skills = temp_folder();
        std::fs::create_dir_all(skills.join("pdf")).unwrap();
        std::fs::write(
            skills.join("pdf").join("SKILL.md"),
            "---\nname: pdf\ndescription: Reads PDFs.\n---\nUse pdftotext -layout.",
        )
        .unwrap();
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    call_stream(crate::tools::SKILL, serde_json::json!({"name": "pdf"})),
                ),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.skills_dir = Some(skills.clone());
        app.roster.current_mut().unwrap().skills = vec!["pdf".into()];
        app.composer.edit = TextEdit::new("read the pdf");
        app.send();
        let first = seen.recv().unwrap();
        assert!(
            first.contains("- pdf: reads pdfs."),
            "offered by description: {first}"
        );
        assert!(
            !first.contains("pdftotext"),
            "its instructions are not sent until read"
        );
        let second = seen.recv().unwrap();
        assert!(second.contains("use pdftotext -layout."), "{second}");
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));
        std::fs::remove_dir_all(&skills).unwrap();
    }

    #[test]
    fn file_tools_run_at_once_in_the_working_folder_and_the_result_goes_back() {
        let folder = temp_folder();
        std::fs::write(folder.join("notes.txt"), "alpha beta").unwrap();
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    call_stream(
                        "edit_file",
                        serde_json::json!({"path": "notes.txt", "old_text": "beta", "new_text": "gamma"}),
                    ),
                ),
                (200, "text/event-stream", STREAM),
            ],
        );
        let agent = app.roster.current_mut().unwrap();
        agent.tools = vec![crate::files::EDIT.into()];
        agent.workdir = Some(folder.to_string_lossy().into_owned());
        app.composer.edit = TextEdit::new("change it");
        app.send();
        let first = seen.recv().unwrap();
        assert!(first.contains("\"edit_file\""), "offered the tool");
        assert_eq!(
            std::fs::read_to_string(folder.join("notes.txt")).unwrap(),
            "alpha gamma"
        );
        let second = seen.recv().unwrap();
        assert!(
            second.contains("replaced 1 occurrence in notes.txt"),
            "{second}"
        );
        assert!(
            !app.awaiting_answer() && !app.busy(),
            "no go-ahead was needed"
        );
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_file_tool_cannot_reach_outside_and_needs_a_working_folder() {
        let folder = temp_folder();
        let outside = folder
            .parent()
            .unwrap()
            .join(format!("oido-escape-{}", uuid::Uuid::new_v4()));
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    call_stream(
                        "write_file",
                        serde_json::json!({"path": format!("../{}", outside.file_name().unwrap().to_string_lossy()), "content": "x"}),
                    ),
                ),
                (200, "text/event-stream", STREAM),
                (
                    200,
                    "text/event-stream",
                    call_stream("read_file", serde_json::json!({"path": "a.txt"})),
                ),
                (200, "text/event-stream", STREAM),
            ],
        );
        let agent = app.roster.current_mut().unwrap();
        agent.tools = vec![crate::files::WRITE.into(), crate::files::READ.into()];
        agent.workdir = Some(folder.to_string_lossy().into_owned());
        app.composer.edit = TextEdit::new("write it");
        app.send();
        let _ = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        assert!(second.contains("outside the working folder"), "{second}");
        assert!(!outside.exists(), "nothing was written outside");

        app.roster.current_mut().unwrap().workdir = None;
        app.composer.edit = TextEdit::new("read it");
        app.send();
        let _ = seen.recv().unwrap();
        let fourth = seen.recv().unwrap();
        assert!(fourth.contains("no working folder"), "{fourth}");
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// A stream in which the model hands `task` to `agent`.
    fn delegate_stream(agent: &str, task: &str) -> &'static str {
        let args = serde_json::json!({"agent": agent, "task": task}).to_string();
        let chunk = serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "dg1", "function": {"name": "delegate", "arguments": args}}]}, "finish_reason": "tool_calls"}]});
        Box::leak(format!("data: {chunk}\n\ndata: [DONE]\n\n").into_boxed_str())
    }

    fn with_team(app: &mut App) {
        let lead = app.roster.current_mut().unwrap();
        let model = lead.model.clone();
        lead.subagents.push(crate::agents::Agent {
            model,
            name: "checker".into(),
            prompt: "You check sums.".into(),
            description: "Checks arithmetic.".into(),
            ..crate::agents::Agent::blank("m1".into())
        });
    }

    #[test]
    fn a_team_member_is_offered_its_own_connected_tools_and_its_call_runs() {
        let script =
            std::env::temp_dir().join(format!("oido-mcp-test-{}.sh", uuid::Uuid::new_v4()));
        std::fs::write(&script, crate::mcp::client::tests::fake_script()).unwrap();
        let tool = "mcp__fake_server__echo";
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    delegate_stream("checker", "echo ping"),
                ),
                (
                    200,
                    "text/event-stream",
                    call_stream(tool, serde_json::json!({"text": "ping"})),
                ),
                (200, "text/event-stream", STREAM),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.mcp_set_kind(crate::mcp::Kind::Local);
        app.mcp.form.name = TextEdit::new("Fake server");
        app.mcp.form.command = TextEdit::new("sh");
        app.mcp.form.args = TextEdit::new(script.display().to_string());
        app.mcp_add();
        app.mcp_add();
        assert_eq!(app.mcp.servers.len(), 1);
        with_team(&mut app);
        let team = &mut app.roster.current_mut().unwrap().subagents;
        team.iter_mut().find(|m| m.name == "checker").unwrap().tools = vec![tool.into()];
        app.composer.edit = TextEdit::new("echo it");
        app.send();
        let lead = seen.recv().unwrap();
        assert!(
            !lead.contains(&format!("\"name\":\"{tool}\"")),
            "the lead does not have it"
        );
        let member = seen.recv().unwrap();
        assert!(
            member.contains(&format!("\"name\":\"{tool}\"")),
            "the member is offered its tool: {member}"
        );
        let after = seen.recv().unwrap();
        assert!(after.contains("pong"), "the member's call ran: {after}");
        let _ = seen.recv().unwrap();
        assert!(!app.busy() && app.delegating.is_empty());
        let _ = std::fs::remove_file(script);
    }

    #[test]
    fn a_lead_hands_a_task_to_a_team_member_that_starts_fresh_and_its_answer_comes_back() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    delegate_stream("Checker", "verify 2+2"),
                ),
                (200, "text/event-stream", STREAM),
                (200, "text/event-stream", STREAM),
            ],
        );
        with_team(&mut app);
        app.composer.edit = TextEdit::new("do the sums");
        app.send();
        let lead = seen.recv().unwrap();
        assert!(
            lead.contains("\"name\":\"delegate\"") && lead.contains("checks arithmetic."),
            "the lead is offered the team: {lead}"
        );
        assert!(
            lead.contains("you lead a team, and the team does the work.")
                && lead.contains("your team:\\n")
                && lead.contains("\\n- checker: checks arithmetic."),
            "the lead is told to hand every task on: {lead}"
        );
        let member = seen.recv().unwrap();
        assert!(
            member.contains("verify 2+2") && member.contains("you check sums."),
            "{member}"
        );
        assert!(
            !member.contains("do the sums") && !member.contains("\"name\":\"delegate\""),
            "it sees only its task, and cannot hand work on"
        );
        let back = seen.recv().unwrap();
        assert!(back.contains("dg1") && back.contains("hello!"), "{back}");
        assert!(!app.busy() && app.delegating.is_empty());
        let card = app.delegated.get("dg1").unwrap();
        assert!(card.ended.is_some() && card.input + card.output == 13);
        assert!(
            app.roster.agent_ref("m1").unwrap().status == AgentStatus::Idle,
            "the member is idle again"
        );
        assert!(matches!(last(&app), Message::Assistant { text, .. } if text == "Hello!"));

        let runs = db.open().store.as_ref().unwrap().list_runs(10).unwrap();
        let child = runs.iter().find(|r| r.agent_name == "checker").unwrap();
        let lead_run = runs
            .iter()
            .find(|r| Some(&r.id) == child.parent.as_ref())
            .unwrap();
        assert_eq!(child.status, Status::Ok);
        let own = |r: &Run| r.input_tokens.unwrap_or(0) + r.output_tokens.unwrap_or(0);
        assert!(
            own(child) == 13 && own(lead_run) == 26,
            "the lead's run counts its own calls (13 when it carried on) and its team member's"
        );
        let lead_id = lead_run.id.clone();
        let shown = crate::runs::nest(runs);
        let at = |f: &dyn Fn(&Run) -> bool| shown.iter().position(f).unwrap();
        assert_eq!(
            at(&|r| r.agent_name == "checker"),
            at(&|r| r.id == lead_id) + 1,
            "a handed-over run is listed right under the run that handed it over"
        );
    }

    #[test]
    fn a_task_for_someone_not_on_the_team_comes_back_as_an_error_the_lead_can_act_on() {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (200, "text/event-stream", delegate_stream("nobody", "x")),
                (200, "text/event-stream", STREAM),
            ],
        );
        with_team(&mut app);
        app.composer.edit = TextEdit::new("go");
        app.send();
        seen.recv().unwrap();
        let back = seen.recv().unwrap();
        assert!(
            back.contains("no team member called") && back.contains("checker"),
            "{back}"
        );
        assert!(!app.busy());
    }

    #[test]
    fn an_agent_with_no_team_hands_a_task_to_a_throwaway_helper_that_has_its_tools_but_cannot_hand_on()
     {
        let db = TempDb::new();
        let (mut app, seen) = app_with_server(
            &db,
            vec![
                (
                    200,
                    "text/event-stream",
                    delegate_stream("helper", "top 3 repos"),
                ),
                (200, "text/event-stream", STREAM),
                (200, "text/event-stream", STREAM),
            ],
        );
        app.roster.current_mut().unwrap().subagents.clear();
        let agents = app.roster.list.len();
        app.composer.edit = TextEdit::new("what is trending");
        app.send();
        let lead = seen.recv().unwrap();
        assert!(
            lead.contains("make one `script` call instead"),
            "the lead is told in its system prompt to hand work on: {lead}"
        );
        let member = seen.recv().unwrap();
        assert!(
            member.contains("top 3 repos") && !member.contains("what is trending"),
            "it sees only its task: {member}"
        );
        for tool in ["shell", "write_file", "web_fetch"] {
            assert!(
                member.contains(&format!("\"name\":\"{tool}\"")),
                "a helper has {tool}"
            );
        }
        for tool in ["delegate", "ask_user_question", "agents", "process"] {
            assert!(
                !member.contains(&format!("\"name\":\"{tool}\"")),
                "a helper has no {tool}"
            );
        }
        let back = seen.recv().unwrap();
        assert!(back.contains("dg1") && back.contains("hello!"), "{back}");
        assert!(!app.busy() && app.delegating.is_empty());
        assert!(
            app.roster.list.len() == agents && app.roster.current().unwrap().subagents.is_empty(),
            "nothing is left on the roster"
        );
    }
}
