//! Notes: short things an agent was told to remember, such as a preference, a fact about the
//! person or a correction, kept across chats (see `docs/memory.md`). The agent proposes one with
//! the [`REMEMBER`] tool; every call waits for the person's go-ahead on a card that shows the note
//! word for word, and only then is it saved. Notes go in the agent's brief from then on.

use serde_json::{Value, json};

use crate::completion::ToolSpec;
use crate::guard::Action;
use crate::guard::actions::Finding;

pub const REMEMBER: &str = "remember";

/// The longest a title, a "when" and a body may be, in characters.
const TITLE: usize = 120;
const APPLIES: usize = 200;
const BODY: usize = 1_000;
/// The most the notes add to a brief, in characters; past it the oldest are left out.
const BRIEF: usize = 8_000;

/// One saved note.
#[derive(Clone, PartialEq, Debug)]
pub struct Note {
    pub id: String,
    /// The agent it is for; `None` for every agent.
    pub agent: Option<String>,
    pub title: String,
    /// When it applies, in the agent's words.
    pub applies: String,
    pub body: String,
    /// The chat it was proposed in.
    pub session: Option<String>,
    pub updated_at: i64,
}

impl Note {
    /// Whether agent `id` is given it.
    pub fn is_for(&self, id: &str) -> bool {
        self.agent.as_deref().is_none_or(|a| a == id)
    }

    fn line(&self) -> String {
        let mut out = format!("- {}", self.title);
        if !self.applies.is_empty() {
            out.push_str(&format!(" ({})", self.applies));
        }
        if !self.body.is_empty() {
            out.push_str(&format!(": {}", self.body.replace('\n', " ")));
        }
        out
    }
}

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: REMEMBER.into(),
        description: "Propose a short note to keep for your later chats: a preference, a fact about the person, or a correction they gave you that will matter again (\"posts on X stay under 280 characters\", \"my calendar is the work one\"). The person sees it word for word and saves it or not; nothing is kept without them. Use it when they ask you to remember something, or after they correct you on something that will come up again. Not for what only matters in this chat, not for the date, time or folder you are given with each message, and never for passwords, keys or other secrets. Your saved notes are in your instructions; to change one, give its title as `replaces`.".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "What to do or know, in a few words, as an instruction to yourself."},
                "when": {"type": "string", "description": "When it applies, starting with \"when\": \"when posting on X\". Leave out if always."},
                "body": {"type": "string", "description": "Anything more, in a sentence or two, as an instruction to yourself (\"Count before sending\"), not an account of what happened. Leave out if the title says it all."},
                "for_all_agents": {"type": "boolean", "description": "True for something every agent should know, such as a fact about the person; false (the default) for something about your own work."},
                "replaces": {"type": "string", "description": "The title of one of your saved notes this one replaces."}
            },
            "required": ["title"]
        }),
    }
}

/// A note the agent asked to keep.
#[derive(Clone, PartialEq, Debug)]
pub struct Proposal {
    pub title: String,
    pub applies: String,
    pub body: String,
    pub for_all: bool,
    pub replaces: Option<String>,
}

/// The note a call proposes, or why it cannot be kept.
pub fn parse(args: &str) -> Result<Proposal, String> {
    let v: Value = serde_json::from_str(args).unwrap_or(Value::Null);
    let field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    let p = Proposal {
        title: field("title"),
        applies: field("when"),
        body: field("body"),
        for_all: v
            .get("for_all_agents")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        replaces: Some(field("replaces")).filter(|r| !r.is_empty()),
    };
    if p.title.is_empty() {
        return Err("Error: a note needs a `title`.".into());
    }
    for (name, text, max) in [
        ("title", &p.title, TITLE),
        ("when", &p.applies, APPLIES),
        ("body", &p.body, BODY),
    ] {
        if text.chars().count() > max {
            return Err(format!(
                "Error: the {name} is longer than {max} characters; make it shorter."
            ));
        }
    }
    let all = format!("{} {} {}", p.title, p.applies, p.body);
    // Models copy the context block the app adds to each message; it is given afresh every time.
    if all.contains(crate::context::NOW_LABEL) {
        return Err("Error: that is the date, time and folder you are given with every message; it needs no note. Keep only what the person told you.".into());
    }
    if !crate::guard::secrets::find(&all).is_empty() {
        return Err("Error: the note holds what looks like a password, key or token, so it was not kept. Never keep secrets in notes.".into());
    }
    Ok(p)
}

/// What holds a call to `name` for the person's go-ahead: every `remember` call, with the note it
/// would keep word for word, so what is allowed is what is saved.
pub fn check(name: &str, args: &str) -> Option<Finding> {
    if name != REMEMBER {
        return None;
    }
    let why = match parse(args) {
        Ok(p) => {
            let mut why = format!(
                "It asks to remember, for {}: “{}”",
                if p.for_all {
                    "every agent"
                } else {
                    "this agent"
                },
                p.title
            );
            if !p.applies.is_empty() {
                why.push_str(&format!(" ({})", p.applies));
            }
            if !p.body.is_empty() {
                why.push_str(&format!(". {}", p.body));
            }
            if let Some(old) = &p.replaces {
                why.push_str(&format!(" It replaces the note “{old}”."));
            }
            why
        }
        // It will be refused when run; the card says why meanwhile.
        Err(e) => e,
    };
    Some(Finding {
        rule: "memory.remember",
        why,
        action: Action::Ask,
    })
}

/// The one-line summary a call is shown with.
pub fn summary(args: &str) -> String {
    parse(args).map_or_else(
        |_| "Remember a note".to_owned(),
        |p| format!("Remember: {}", p.title),
    )
}

/// The note `p` makes for agent `agent` in chat `session`: the one it replaces among `notes` keeps
/// its id, so it is changed in place. `Err` when it names a note the agent does not have.
pub fn make(p: Proposal, notes: &[Note], agent: &str, session: &str) -> Result<Note, String> {
    let id = match &p.replaces {
        Some(old) => notes
            .iter()
            .find(|n| n.is_for(agent) && n.title.eq_ignore_ascii_case(old))
            .map(|n| n.id.clone())
            .ok_or_else(|| format!("Error: you have no note called “{old}” to replace."))?,
        None => crate::model::new_id(),
    };
    Ok(Note {
        id,
        agent: (!p.for_all).then(|| agent.to_owned()),
        title: p.title,
        applies: p.applies,
        body: p.body,
        session: Some(session.to_owned()),
        updated_at: crate::app::now(),
    })
}

/// What agent `agent`'s brief gets from `notes` (oldest first): the notes it is given, as many of
/// the newest as fit, or nothing when it has none.
pub fn brief(notes: &[Note], agent: &str) -> String {
    let mut lines = Vec::new();
    let mut size = 0;
    for n in notes.iter().rev().filter(|n| n.is_for(agent)) {
        let line = n.line();
        size += line.len() + 1;
        if size > BRIEF {
            break;
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return String::new();
    }
    lines.reverse();
    format!(
        "Notes the person approved for you to keep from earlier chats. Follow each where it applies; what they say now comes first.\n{}",
        lines.join("\n")
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn note(id: &str, agent: Option<&str>, title: &str) -> Note {
        Note {
            id: id.into(),
            agent: agent.map(str::to_owned),
            title: title.into(),
            applies: String::new(),
            body: String::new(),
            session: None,
            updated_at: 0,
        }
    }

    #[test]
    fn every_remember_call_waits_and_its_card_shows_the_note_word_for_word() {
        let f = check(
            REMEMBER,
            r#"{"title":"Keep X posts under 280 characters","when":"when posting on X","body":"Count before sending.","for_all_agents":true}"#,
        )
        .unwrap();
        assert_eq!((f.rule, f.action), ("memory.remember", Action::Ask));
        assert_eq!(
            f.why,
            "It asks to remember, for every agent: “Keep X posts under 280 characters” (when posting on X). Count before sending."
        );
        assert!(check("shell", "{}").is_none());
    }

    #[test]
    fn a_note_needs_a_title_fits_its_limits_and_holds_no_secret() {
        assert!(parse(r#"{"title":"  "}"#).is_err());
        assert!(parse(&format!(r#"{{"title":"{}"}}"#, "a".repeat(TITLE + 1))).is_err());
        assert!(
            parse(
                r#"{"title":"My key","body":"sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789"}"#
            )
            .is_err()
        );
        let copied = format!(
            r#"{{"title":"User context","body":"{} Tuesday, 12:35"}}"#,
            crate::context::NOW_LABEL
        );
        assert!(parse(&copied).is_err(), "the context block is not a note");
        let p = parse(r#"{"title":"Work calendar","replaces":" "}"#).unwrap();
        assert_eq!((p.for_all, p.replaces), (false, None));
    }

    #[test]
    fn a_replacement_keeps_the_old_notes_id_and_only_an_agents_own_can_be_replaced() {
        let notes = [
            note("n1", Some("a"), "Work calendar"),
            note("n2", Some("b"), "Theirs"),
        ];
        let p = |r: &str| parse(&format!(r#"{{"title":"New","replaces":"{r}"}}"#)).unwrap();
        assert_eq!(make(p("work CALENDAR"), &notes, "a", "s").unwrap().id, "n1");
        assert!(make(p("Theirs"), &notes, "a", "s").is_err());
        let fresh = make(
            parse(r#"{"title":"T","for_all_agents":true}"#).unwrap(),
            &notes,
            "a",
            "s",
        )
        .unwrap();
        assert_eq!((fresh.agent, fresh.session.as_deref()), (None, Some("s")));
    }

    #[test]
    fn the_brief_gets_the_agents_own_notes_and_shared_ones_newest_kept_when_too_many() {
        let notes = [
            note("1", Some("a"), "Mine"),
            note("2", None, "Everyone's"),
            note("3", Some("b"), "Theirs"),
        ];
        let b = brief(&notes, "a");
        assert!(
            b.contains("- Mine\n- Everyone's") && !b.contains("Theirs"),
            "{b}"
        );
        assert_eq!(brief(&notes[2..], "a"), "");
        let many: Vec<Note> = (0..200)
            .map(|i| {
                note(
                    &i.to_string(),
                    None,
                    &format!("note {i} {}", "x".repeat(80)),
                )
            })
            .collect();
        let b = brief(&many, "a");
        assert!(b.len() <= BRIEF + 200 && b.contains("note 199") && !b.contains("note 0 "));
    }
}
