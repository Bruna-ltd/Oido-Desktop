//! Workflows started by a message (`docs/workflow-builder.md`, ADR-13): each message a channel
//! hears is matched against the published message triggers; the first that fits starts its
//! workflow with the message, and a message to the bot that started one is not also handed to the
//! agent's chat. One run per workflow at a time, a short queue behind it, and a cap on runs an hour
//! so a loop or a flood cannot run away.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::{Value, json};

use super::{Heard, Kind, Place, Quote, STALE_SECS};
use crate::app::App;
use crate::workflow::Saved;
use crate::workflow::definition::{Heard as Hears, MESSAGE, MessageTrigger, Senders, Trigger};
use crate::workflow::engine::Started;

/// Most messages waiting behind one workflow's run; past it the oldest is dropped.
const QUEUE: usize = 10;
/// Most runs one trigger starts in an hour; past it the trigger pauses until published again.
const PER_HOUR: usize = 30;
const HOUR: i64 = 60 * 60;

/// What the triggers keep while the app runs.
#[derive(Default)]
pub struct MessageRuns {
    /// Messages waiting for their workflow's run to end, by workflow id.
    waiting: HashMap<String, VecDeque<Pending>>,
    /// When each workflow's recent runs started, by workflow id.
    started: HashMap<String, VecDeque<i64>>,
    /// Workflows whose trigger paused itself, by id.
    pub paused: HashSet<String>,
}

/// A message that fits a trigger, ready to start its workflow.
#[derive(Clone, Debug)]
struct Pending {
    kind: Kind,
    message: Value,
    outside: Option<&'static str>,
    /// Where a reply goes, and what it quotes: a message to the bot whose trigger replies.
    reply: Option<(Place, Option<Quote>)>,
    who: String,
}

/// The message as a run reads it, whether it was to the bot, and its chat's name, for matching.
struct Seen {
    message: Value,
    to_bot: bool,
    place: Option<Place>,
    quote: Option<Quote>,
}

impl App {
    /// Starts the workflow whose trigger fits what `kind` heard at `now`, if one does. True when a
    /// message to the bot was taken by one, so it goes no further.
    pub(super) fn trigger_on(&mut self, kind: Kind, heard: &Heard, now: i64) -> bool {
        // A voice note is matched by its words, once `hear` has them (see `voice_heard`).
        // ponytail: so a stranger's voice note never fits an `anyone` trigger; transcribe here too
        // if that matters.
        if let Heard::Message {
            picture: Some(super::Picture { bytes: Ok(b), .. }),
            ..
        } = heard
            && self.voice.ready()
            && crate::stt::sniff(b)
        {
            return false;
        }
        let Some(seen) = self.seen(kind, heard) else {
            return false;
        };
        let sent = seen.message["at"].as_i64().unwrap_or(now);
        if now - sent > STALE_SECS {
            return false;
        }
        let Some((wf, m)) = self.fitting(kind, &seen) else {
            return false;
        };
        let trusted = seen.message["trusted"].as_bool() == Some(true);
        // Only a trigger for messages to the bot takes one from the chat (and answers it); one
        // that hears every message watches, and the chat still answers.
        let takes = seen.to_bot && m.heard == Hears::ToBot;
        let who = format!(
            "{}: {}{}",
            kind.title(),
            seen.message["sender_name"].as_str().unwrap_or_default(),
            seen.message["chat_name"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(|c| format!(" in {c}"))
                .unwrap_or_default()
        );
        let pending = Pending {
            kind,
            outside: (!trusted).then_some("a message from someone other than you"),
            reply: (takes && m.reply)
                .then(|| seen.place.clone().map(|p| (p, seen.quote.clone())))
                .flatten(),
            message: seen.message,
            who,
        };
        let taken = self.start_or_wait(&wf.id, pending, now);
        takes && taken
    }

    /// What `heard` is as a run reads it: a message to the bot or one only seen, never a command
    /// or a press.
    fn seen(&self, kind: Kind, heard: &Heard) -> Option<Seen> {
        let c = self.channels.get(kind);
        let mark = |sender: &str| {
            let user = c.user(sender);
            (user.is_some(), user.is_some_and(|u| u.trusted))
        };
        match heard {
            Heard::Message {
                from,
                place,
                id,
                at,
                text,
                picture,
            } => {
                let (paired, trusted) = mark(&from.id);
                let file = picture.as_ref().map(|p| p.name.clone()).unwrap_or_default();
                Some(Seen {
                    message: json!({
                        "text": text.trim(), "file": file, "channel": kind.as_str(),
                        "chat": place.chat, "chat_name": "", "sender": from.id,
                        "sender_name": from.name, "paired": paired, "trusted": trusted,
                        "id": id.clone().unwrap_or_default(), "at": at,
                    }),
                    to_bot: true,
                    quote: Quote::of(
                        id.clone(),
                        text.trim(),
                        picture.as_ref().map(|p| p.name.as_str()),
                    ),
                    place: Some(place.clone()),
                })
            }
            Heard::Overheard(m) => {
                let (paired, trusted) = mark(&m.sender);
                Some(Seen {
                    message: json!({
                        "text": m.text, "file": m.file.clone().unwrap_or_default(),
                        "channel": kind.as_str(), "chat": m.chat,
                        "chat_name": m.chat_name.clone().unwrap_or_default(),
                        "sender": m.sender, "sender_name": m.sender_name, "paired": paired,
                        "trusted": trusted, "id": m.msg_id.clone().unwrap_or_default(), "at": m.at,
                    }),
                    to_bot: false,
                    place: None,
                    quote: None,
                })
            }
            Heard::Command { .. } | Heard::Press { .. } => None,
        }
    }

    /// The first published workflow, in the order they went live, whose message trigger fits.
    fn fitting(&self, kind: Kind, seen: &Seen) -> Option<(Saved, MessageTrigger)> {
        self.live_triggers(kind.as_str())
            .into_iter()
            .find(|(_, m)| fits(m, seen))
            .map(|(w, m)| (w.clone(), m.clone()))
    }

    /// The names of the other published workflows a message on `channel` can start, oldest
    /// publication first, leaving out `own`.
    pub fn listening_on(&self, channel: &str, own: Option<&str>) -> Vec<String> {
        self.live_triggers(channel)
            .into_iter()
            .filter(|(w, _)| Some(w.id.as_str()) != own)
            .map(|(w, _)| w.name.clone())
            .collect()
    }

    /// The published workflows a message on `channel` can start, with their triggers, oldest
    /// publication first; one paused is left out.
    fn live_triggers(&self, channel: &str) -> Vec<(&Saved, &MessageTrigger)> {
        let mut live: Vec<(&Saved, i64, &MessageTrigger)> = self
            .workflows
            .iter()
            .filter(|w| !self.msg_runs.paused.contains(&w.id))
            .filter_map(|w| {
                let p = w.published.as_ref()?;
                match &p.definition.trigger {
                    Trigger::Message(m) if m.channel == channel => Some((w, p.at, m)),
                    _ => None,
                }
            })
            .collect();
        live.sort_by_key(|(_, at, _)| *at);
        live.into_iter().map(|(w, _, m)| (w, m)).collect()
    }

    /// Starts `wf_id` with `p`, or keeps `p` until its run in progress ends. False when the
    /// trigger has just paused itself instead, so the message goes where it would have gone.
    fn start_or_wait(&mut self, wf_id: &str, p: Pending, now: i64) -> bool {
        if self.wf_jobs.contains_key(wf_id) {
            let q = self.msg_runs.waiting.entry(wf_id.to_owned()).or_default();
            if q.len() >= QUEUE {
                q.pop_front();
                eprintln!(
                    "oido: a message waiting for workflow {wf_id} was dropped: too many wait"
                );
            }
            q.push_back(p);
            return true;
        }
        let starts = self.msg_runs.started.entry(wf_id.to_owned()).or_default();
        while starts.front().is_some_and(|t| now - t >= HOUR) {
            starts.pop_front();
        }
        if starts.len() >= PER_HOUR {
            self.msg_runs.paused.insert(wf_id.to_owned());
            self.msg_runs.waiting.remove(wf_id);
            let name = self.workflow_name(wf_id);
            crate::notify::post(crate::notify::Note {
                title: format!("{name} paused"),
                body: format!(
                    "Messages started it {PER_HOUR} times in an hour, so it stopped listening. Publish it again to turn it back on."
                ),
                chat: None,
            });
            return false;
        }
        starts.push_back(now);
        self.start_message_run(wf_id, p);
        true
    }

    fn workflow_name(&self, wf_id: &str) -> String {
        self.workflows
            .iter()
            .find(|w| w.id == wf_id)
            .map_or_else(|| "A workflow".to_owned(), |w| w.name.clone())
    }

    /// Runs `wf_id` for message `p`, once the agent's approvals allow, and replies when it ends.
    fn start_message_run(&mut self, wf_id: &str, p: Pending) {
        let Some(wf) = self.workflows.iter().find(|w| w.id == wf_id).cloned() else {
            return;
        };
        let Some(Trigger::Message(m)) = wf.live().map(|d| d.trigger.clone()) else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.wf_jobs.insert(wf.id.clone(), Arc::clone(&cancel));
        let at = crate::guard::ask::Where::Workflow(wf.id.clone());
        let agent = m.agent.clone();
        self.approve_unattended(
            &wf.clone(),
            &agent.clone(),
            at,
            Arc::clone(&cancel),
            move |app, refused| {
                if let Some(why) = refused {
                    app.message_run_ended(&wf.id, &p, Err(why));
                    return;
                }
                let started = Started {
                    message: p.message.clone(),
                    outside: p.outside,
                };
                let (id, ended) = (wf.id.clone(), p.clone());
                let launched = app.launch_flow_with(
                    &wf,
                    &agent,
                    &m.inputs,
                    Some(started),
                    &p.who,
                    None,
                    cancel,
                    move |app, record, _| {
                        let result = match record.status {
                            crate::workflow::RunStatus::Succeeded => Ok(record.output.clone()),
                            crate::workflow::RunStatus::Stopped => Err("it was stopped".to_owned()),
                            _ => Err(record.error.clone()),
                        };
                        app.message_run_ended(&id, &ended, result);
                    },
                );
                if let Err(why) = launched {
                    app.message_run_ended(&wf.id, &p, Err(why));
                }
            },
        );
    }

    /// A run for message `p` ended with its result, or why it failed: the reply goes back, and the
    /// next waiting message starts.
    fn message_run_ended(&mut self, wf_id: &str, p: &Pending, result: Result<String, String>) {
        self.wf_jobs.remove(wf_id);
        if let Some((place, quote)) = &p.reply {
            let said = match &result {
                Ok(text) if text.trim().is_empty() => "Done.".to_owned(),
                Ok(text) => text.clone(),
                Err(why) => format!("⚠️ {} failed: {why}", self.workflow_name(wf_id)),
            };
            self.channels
                .get_mut(p.kind)
                .say_quoting(place, &said, Vec::new(), quote.clone());
        }
        let next = self
            .msg_runs
            .waiting
            .get_mut(wf_id)
            .and_then(VecDeque::pop_front);
        if let Some(next) = next {
            self.start_or_wait(wf_id, next, crate::app::now());
        }
    }

    /// For tests: a run of `wf_id` that was held by something else ends, so what waits goes.
    #[cfg(test)]
    pub(super) fn held_run_ended(&mut self, wf_id: &str) {
        self.wf_jobs.remove(wf_id);
        let next = self
            .msg_runs
            .waiting
            .get_mut(wf_id)
            .and_then(VecDeque::pop_front);
        if let Some(next) = next {
            self.start_or_wait(wf_id, next, crate::app::now());
        }
    }

    /// Publishing a workflow again turns its paused trigger back on.
    pub(crate) fn trigger_republished(&mut self, wf_id: &str) {
        self.msg_runs.paused.remove(wf_id);
        self.msg_runs.started.remove(wf_id);
    }
}

/// Whether message `seen` fits trigger `m`: what it hears, from whom, where, and its condition.
fn fits(m: &MessageTrigger, seen: &Seen) -> bool {
    let msg = &seen.message;
    if !seen.to_bot && m.heard == Hears::ToBot {
        return false;
    }
    let flag = |k: &str| msg[k].as_bool() == Some(true);
    let from_ok = match m.from {
        Senders::Trusted => flag("trusted"),
        Senders::Paired => flag("paired"),
        Senders::Anyone => true,
    };
    if !from_ok {
        return false;
    }
    if !m.chats.is_empty() {
        let names =
            ["chat", "chat_name", "sender_name"].map(|k| msg[k].as_str().unwrap_or_default());
        let named = m.chats.iter().any(|c| {
            let c = c.trim().trim_start_matches('#');
            names
                .iter()
                .any(|n| !n.is_empty() && n.trim_start_matches('#').eq_ignore_ascii_case(c))
        });
        if !named {
            return false;
        }
    }
    m.when.trim().is_empty() || crate::workflow::expr::holds(&m.when, MESSAGE, msg)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn seen(to_bot: bool, paired: bool, trusted: bool, chat_name: &str, text: &str) -> Seen {
        Seen {
            message: json!({"text": text, "chat": "C9", "chat_name": chat_name,
                            "sender_name": "Ann", "paired": paired, "trusted": trusted}),
            to_bot,
            place: None,
            quote: None,
        }
    }

    #[test]
    fn a_trigger_fits_by_what_it_hears_whom_from_where_and_its_condition() {
        let m = MessageTrigger {
            channel: "telegram".into(),
            ..MessageTrigger::default()
        };
        assert!(fits(&m, &seen(true, true, false, "", "hi")));
        assert!(!fits(&m, &seen(true, false, false, "", "hi")), "a stranger");
        assert!(!fits(&m, &seen(false, true, false, "", "hi")), "only seen");
        let all = MessageTrigger {
            heard: Hears::All,
            from: Senders::Anyone,
            chats: vec!["#Accounts".into()],
            when: "message.text.contains(\"invoice\")".into(),
            ..m.clone()
        };
        assert!(fits(
            &all,
            &seen(false, false, false, "accounts", "an invoice")
        ));
        assert!(!fits(
            &all,
            &seen(false, false, false, "accounts", "lunch?")
        ));
        assert!(!fits(
            &all,
            &seen(false, false, false, "random", "an invoice")
        ));
        let mine = MessageTrigger {
            from: Senders::Trusted,
            ..m
        };
        assert!(!fits(&mine, &seen(true, true, false, "", "hi")));
        assert!(fits(&mine, &seen(true, true, true, "", "hi")));
    }
}
