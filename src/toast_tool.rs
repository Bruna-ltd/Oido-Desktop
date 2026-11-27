//! The `notify` tool: an agent shows you a toast (docs/toasts.md). It has no buttons; clicking
//! the toast opens the chat it came from. A chat or task may raise one every few seconds.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::app::App;
use crate::completion::ToolSpec;
use crate::model::Message;
use crate::toasts::{Kind, Toast};

pub const NAME: &str = "notify";
/// The longest an agent's toast may stay, when it gives a time.
const LONGEST: u64 = 300;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: NAME.into(),
        description: "Show the person a short notice in the corner of the Oido window, for something they should know without reading the chat: a long task finished, something needs their attention, a check failed. Keep the title to a few words. Info and success notices hide after a few seconds; warnings and errors stay until closed. Not for questions (ask instead) and not for every step: one notice every few seconds at most, others are dropped.".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "A few words."},
                "body": {"type": "string", "description": "One or two short sentences under the title."},
                "kind": {"type": "string", "enum": ["info", "success", "warning", "error"], "description": "Default info."},
                "seconds": {"type": "integer", "minimum": 1, "maximum": LONGEST, "description": "How long it stays instead of its kind's time."},
                "stays": {"type": "boolean", "description": "Stays until the person closes it."}
            },
            "required": ["title"]
        }),
    }
}

/// A line saying what a call shows, for lists.
pub fn summary(args: &str) -> String {
    serde_json::from_str::<Value>(args)
        .ok()
        .and_then(|v| v.get("title")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| args.to_owned())
}

/// What a call asks to show. Plain data, so a worker thread can hand it to the UI thread.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub title: String,
    pub body: Option<String>,
    pub kind: Kind,
    /// Its own time, or `Some(None)` to stay until closed; none for its kind's.
    pub life: Option<Option<Duration>>,
}

/// Reads a call's arguments. Errs, in words the model can act on.
pub fn parse(args: &str) -> Result<Notice, String> {
    let v: Value = serde_json::from_str(args).map_err(|_| "the arguments are not JSON")?;
    let text = |key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let title = text("title").ok_or("give the notice a title")?;
    let kind = match text("kind").as_deref() {
        None | Some("info") => Kind::Info,
        Some("success") => Kind::Success,
        Some("warning") => Kind::Warning,
        Some("error") => Kind::Error,
        Some(other) => {
            return Err(format!(
                "there is no kind {other:?}; use info, success, warning or error"
            ));
        }
    };
    let life = if v.get("stays").and_then(Value::as_bool) == Some(true) {
        Some(None)
    } else {
        match v.get("seconds") {
            None | Some(Value::Null) => None,
            Some(n) => {
                let n = n
                    .as_u64()
                    .filter(|n| *n >= 1)
                    .ok_or("seconds is a whole number from 1")?;
                Some(Some(Duration::from_secs(n.min(LONGEST))))
            }
        }
    };
    Ok(Notice {
        title,
        body: text("body"),
        kind,
        life,
    })
}

impl App {
    /// Answers the chat's waiting `notify` calls.
    pub(crate) fn run_notify_calls(&mut self, sid: &str) {
        let Some(owner) = self.roster.owner_of(sid) else {
            return;
        };
        let agent = owner.name.clone();
        let calls: Vec<(String, String)> = match owner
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
        for (id, args) in calls {
            let told = match parse(&args) {
                Ok(n) => self.raise_notice(sid, &agent, sid, n),
                Err(why) => format!("Error: {why}."),
            };
            self.resolve(sid, &id, told, true);
        }
    }

    /// Shows `notice` from `agent`, at most one each few seconds from `source` (a chat, or a
    /// worker's run); clicking it opens chat `chat`. Says what happened, for the model.
    pub(crate) fn raise_notice(
        &mut self,
        source: &str,
        agent: &str,
        chat: &str,
        notice: Notice,
    ) -> String {
        let mut toast = Toast::new(notice.kind, format!("{agent}: {}", notice.title)).opens(chat);
        if let Some(body) = notice.body {
            toast = toast.body(body);
        }
        toast = match notice.life {
            None => toast,
            Some(Some(d)) => toast.lasts(d),
            Some(None) => toast.stays(),
        };
        if self.toasts.show_from(source, toast, Instant::now()) {
            "Shown.".to_owned()
        } else {
            "Not shown: you showed one a moment ago. Wait a few seconds, and only for what matters."
                .to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_reads_its_title_kind_and_time() {
        assert_eq!(
            parse(r#"{"title": " Done ", "body": "", "kind": "success", "seconds": 9}"#),
            Ok(Notice {
                title: "Done".into(),
                body: None,
                kind: Kind::Success,
                life: Some(Some(Duration::from_secs(9))),
            })
        );
        let n = parse(r#"{"title": "Look", "stays": true, "seconds": 3}"#).unwrap();
        assert_eq!((n.kind, n.life), (Kind::Info, Some(None)), "stays wins");
        assert_eq!(
            parse(r#"{"title": "a", "seconds": 99999}"#).unwrap().life,
            Some(Some(Duration::from_secs(LONGEST)))
        );
    }

    #[test]
    fn a_bad_call_says_what_to_fix() {
        assert!(parse("{}").unwrap_err().contains("title"));
        assert!(
            parse(r#"{"title": "a", "kind": "loud"}"#)
                .unwrap_err()
                .contains("info, success")
        );
        assert!(parse(r#"{"title": "a", "seconds": 0}"#).is_err());
        assert!(parse("nope").is_err());
    }

    #[test]
    fn every_agent_can_show_a_notice_from_its_chat_and_a_click_opens_it() {
        use crate::testing::{EVENTS, TempDb, app_with_server, call_stream, text_stream};
        let db = TempDb::new();
        let call = call_stream(
            NAME,
            json!({"title": "Report ready", "body": "In reports/.", "kind": "success"}),
        );
        let (mut app, seen) = app_with_server(
            &db,
            vec![(200, EVENTS, call), (200, EVENTS, text_stream("Told you."))],
        );
        app.roster.current_mut().unwrap().tools = Vec::new();
        app.composer.edit = rune::TextEdit::new("write the report and tell me");
        app.send();
        assert!(
            seen.recv().unwrap().contains("\"name\":\"notify\""),
            "offered without choosing it"
        );
        let told = seen.recv().unwrap();
        assert!(
            told.contains("shown."),
            "the model is told (lowercased): {told}"
        );
        let agent = app.current().unwrap().name.clone();
        let sid = app.current().unwrap().chat().id.clone();
        let shown = app.toasts.on_screen();
        assert_eq!(shown.len(), 1);
        let t = &shown[0].toast;
        assert_eq!(t.title, format!("{agent}: Report ready"));
        assert_eq!(
            (t.kind, t.body.as_deref(), t.chat.as_deref()),
            (Kind::Success, Some("In reports/."), Some(sid.as_str()))
        );
    }

    #[test]
    fn the_toast_names_the_agent_and_a_quick_second_is_dropped() {
        let mut app = App::new(None);
        let n = parse(r#"{"title": "Report ready", "kind": "success"}"#).unwrap();
        assert_eq!(app.raise_notice("c1", "Scout", "c1", n.clone()), "Shown.");
        assert!(
            app.raise_notice("c1", "Scout", "c1", n.clone())
                .starts_with("Not shown")
        );
        assert_eq!(
            app.raise_notice("c2", "Ledger", "c2", n),
            "Shown.",
            "per source"
        );
        let shown = app.toasts.on_screen();
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].toast.title, "Scout: Report ready");
        assert_eq!(shown[0].toast.chat.as_deref(), Some("c1"));
    }
}
