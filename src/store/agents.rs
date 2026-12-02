//! Agents with their team members, chats and messages.

use std::collections::HashMap;

use super::{Result, Store};
use crate::agents::Agent;
use crate::avatars::Avatar;
use crate::model::{AgentStatus, Message, Session, chat};
use crate::models::ModelRef;

impl Store {
    /// Every agent with its team, chats and messages, in their saved order. Which agents are
    /// running is not stored, so all load idle.
    pub fn load_agents(&self) -> Result<Vec<Agent>> {
        let mut messages: HashMap<String, Vec<Message>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare_cached(self.sql("ListMessages")?)?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (session, body) = row?;
                messages
                    .entry(session)
                    .or_default()
                    .push(serde_json::from_str(&body)?);
            }
        }
        let mut sessions: HashMap<String, Vec<Session>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare_cached(self.sql("ListSessions")?)?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (agent, id, title) = row?;
                let msgs = messages.remove(&id).unwrap_or_default();
                sessions.entry(agent).or_default().push(Session {
                    id,
                    title,
                    messages: msgs,
                });
            }
        }
        let mut top: Vec<Agent> = Vec::new();
        let mut members: Vec<(String, Agent)> = Vec::new();
        // Chats made up for agents that had none saved: saved below, so a message sent in one has a
        // row to belong to.
        let mut made_up: Vec<(String, Session)> = Vec::new();
        {
            let mut stmt = self.conn.prepare_cached(self.sql("ListAgents")?)?;
            // The row as an agent, but for what needs more than a column read: its skills and
            // tools (JSON), its chats, and which one is open.
            let rows = stmt.query_map([], |r| {
                let provider: Option<String> = r.get(10)?;
                let model: Option<String> = r.get(4)?;
                let agent = Agent {
                    id: r.get(0)?,
                    name: r.get(2)?,
                    prompt: r.get(3)?,
                    // A model is a provider and an id together; half of one is no model.
                    model: provider
                        .zip(model)
                        .map(|(provider, id)| ModelRef { provider, id }),
                    hue: r.get(5)?,
                    pinned: r.get::<_, i64>(6)? != 0,
                    status: AgentStatus::Idle,
                    skills: Vec::new(),
                    tools: Vec::new(),
                    subagents: Vec::new(),
                    workdir: r.get(11)?,
                    trust_workdir: r.get::<_, i64>(13)? != 0,
                    channel_topics: Vec::new(),
                    blocked: Vec::new(),
                    approvals: crate::guard::Approvals::default(),
                    workflows: Vec::new(),
                    description: r.get(12)?,
                    avatar: Avatar::from_columns(r.get(15)?, r.get(16)?),
                    active: 0,
                    sessions: Vec::new(),
                };
                Ok((
                    r.get::<_, Option<String>>(1)?,
                    agent,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, String>(14)?,
                    r.get::<_, String>(17)?,
                    r.get::<_, String>(18)?,
                    r.get::<_, String>(19)?,
                ))
            })?;
            for row in rows {
                let (
                    parent,
                    mut agent,
                    skills,
                    tools,
                    active,
                    topics,
                    blocked,
                    workflows,
                    approvals,
                ) = row?;
                agent.skills = serde_json::from_str(&skills)?;
                agent.tools = serde_json::from_str(&tools)?;
                agent.channel_topics = serde_json::from_str(&topics)?;
                agent.blocked = serde_json::from_str(&blocked)?;
                agent.workflows = serde_json::from_str(&workflows)?;
                agent.approvals = serde_json::from_str(&approvals)?;
                let mut chats = sessions.remove(&agent.id).unwrap_or_default();
                if chats.is_empty() {
                    let first = chat("New chat", Vec::new());
                    made_up.push((agent.id.clone(), first.clone()));
                    chats.push(first);
                }
                agent.active = (active.max(0) as usize).min(chats.len() - 1);
                agent.sessions = chats;
                match parent {
                    None => top.push(agent),
                    Some(p) => members.push((p, agent)),
                }
            }
        }
        for (agent, session) in &made_up {
            self.save_session(agent, session, 0)?;
        }
        for (parent, member) in members {
            if let Some(p) = top.iter_mut().find(|a| a.id == parent) {
                p.subagents.push(member);
            }
        }
        Ok(top)
    }

    /// The agent's own row (not its chats). `position` is its place among its siblings.
    pub fn save_agent(&self, a: &Agent, parent: Option<&str>, position: usize) -> Result<()> {
        let (avatar_preset, avatar_image) = Avatar::columns(a.avatar.as_ref());
        self.conn
            .prepare_cached(self.sql("UpsertAgent")?)?
            .execute(rusqlite::params![
                &a.id,
                parent,
                &a.name,
                &a.prompt,
                a.model.as_ref().map(|m| &m.id),
                a.hue,
                i64::from(a.pinned),
                serde_json::to_string(&a.skills)?,
                serde_json::to_string(&a.tools)?,
                a.active as i64,
                position as i64,
                a.model.as_ref().map(|m| &m.provider),
                &a.workdir,
                &a.description,
                i64::from(a.trust_workdir),
                serde_json::to_string(&a.channel_topics)?,
                avatar_preset,
                avatar_image,
                serde_json::to_string(&a.blocked)?,
                serde_json::to_string(&a.workflows)?,
                serde_json::to_string(&a.approvals)?,
            ])?;
        Ok(())
    }

    /// An agent, its chats and their messages, and its team the same way, in one step.
    pub fn save_agent_tree(&self, a: &Agent, parent: Option<&str>, position: usize) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.write_tree(a, parent, position)?;
        tx.commit()?;
        Ok(())
    }

    /// Writes every agent: for the first launch.
    pub fn save_roster(&self, list: &[Agent]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (i, a) in list.iter().enumerate() {
            self.write_tree(a, None, i)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The tree's rows, inside whatever transaction the caller opened (SQLite has no nesting).
    fn write_tree(&self, a: &Agent, parent: Option<&str>, position: usize) -> Result<()> {
        self.save_agent(a, parent, position)?;
        for (i, s) in a.sessions.iter().enumerate() {
            self.save_session(&a.id, s, i)?;
            for (seq, m) in s.messages.iter().enumerate() {
                self.put_message(&s.id, seq, m)?;
            }
        }
        for (i, member) in a.subagents.iter().enumerate() {
            self.write_tree(member, Some(&a.id), i)?;
        }
        Ok(())
    }

    /// Removes an agent; its team, chats and messages go with it.
    pub fn delete_agent(&self, id: &str) -> Result<()> {
        self.conn
            .prepare_cached(self.sql("DeleteAgent")?)?
            .execute([id])?;
        Ok(())
    }

    pub fn save_session(&self, agent_id: &str, s: &Session, position: usize) -> Result<()> {
        self.conn
            .prepare_cached(self.sql("UpsertSession")?)?
            .execute((&s.id, agent_id, &s.title, position as i64))?;
        Ok(())
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        self.conn
            .prepare_cached(self.sql("DeleteSession")?)?
            .execute([id])?;
        Ok(())
    }

    /// Removes chat `id` and renumbers the agent's chats left, `rest`, in one step. Chats keep
    /// positions 0..n: a new one is saved at the end by its index, and the open one is
    /// remembered by its index, so a gap would reorder the tabs.
    pub fn remove_session(&self, id: &str, agent_id: &str, rest: &[Session]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.delete_session(id)?;
        for (i, s) in rest.iter().enumerate() {
            self.save_session(agent_id, s, i)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Adds the message at `seq`, or replaces it (an approval decided in place).
    pub fn put_message(&self, session_id: &str, seq: usize, m: &Message) -> Result<()> {
        self.conn
            .prepare_cached(self.sql("PutMessage")?)?
            .execute((session_id, seq as i64, serde_json::to_string(m)?))?;
        Ok(())
    }

    /// What agent `agent_id` and the person said in its chats other than `skip` that matches
    /// `query`, an FTS5 query (see [`crate::recall::queries`]), best first, at most `limit`.
    pub fn search_messages(
        &self,
        agent_id: &str,
        skip: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::recall::Hit>> {
        let mut stmt = self.conn.prepare_cached(self.sql("SearchMessages")?)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map((query, agent_id, skip, limit), |r| {
            Ok(crate::recall::Hit {
                session: r.get(0)?,
                title: r.get(1)?,
                seq: r.get(2)?,
                at: r.get(3)?,
                cut: r.get(4)?,
                by: r.get(5)?,
                channel: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::agents::Agent;
    use crate::store::Store;
    use crate::vault::Vault;

    #[test]
    fn an_agent_saved_without_a_chat_gets_one_that_is_saved_so_its_messages_can_be() {
        use crate::model::Message;
        let db = Store::in_memory(Vault::fixed([1; 32])).unwrap();
        let mut lone = Agent::blank("lone".into());
        lone.name = "Lone".into();
        db.save_agent(&lone, None, 0).unwrap();
        let loaded = db.load_agents().unwrap();
        let chat = loaded[0].chat().id.clone();
        // Before this, saving the first message failed: FOREIGN KEY constraint failed.
        db.put_message(&chat, 0, &Message::User("hello".into()))
            .unwrap();
        let again = db.load_agents().unwrap();
        assert_eq!(again[0].sessions.len(), 1, "no second chat is made up");
        assert_eq!(again[0].chat().id, chat, "the same chat comes back");
        assert_eq!(again[0].chat().messages.len(), 1);
    }

    #[test]
    fn chats_are_searchable_as_they_are_saved_changed_and_deleted() {
        use crate::model::{Message, Outcome, chat};
        let db = Store::in_memory(Vault::fixed([1; 32])).unwrap();
        let mut a = Agent::blank("a".into());
        a.name = "A".into();
        a.sessions = vec![chat("Trip", vec![]), chat("Now", vec![])];
        let mut b = Agent::blank("b".into());
        b.name = "B".into();
        b.sessions = vec![chat("Other", vec![])];
        db.save_roster(&[a.clone(), b.clone()]).unwrap();
        let (trip, now, other) = (&a.sessions[0].id, &a.sessions[1].id, &b.sessions[0].id);
        db.put_message(
            trip,
            0,
            &Message::User("My flight to Lárnaca leaves at 9".into()),
        )
        .unwrap();
        db.put_message(
            trip,
            1,
            &Message::reply("Noted the flight.", None, Outcome::Done),
        )
        .unwrap();
        db.put_message(now, 0, &Message::User("flight again".into()))
            .unwrap();
        db.put_message(other, 0, &Message::User("flight elsewhere".into()))
            .unwrap();
        let find = |q: &str| {
            let (all, _) = crate::recall::queries(q).unwrap();
            db.search_messages("a", now, &all, 10).unwrap()
        };
        let hits = find("flight");
        assert_eq!(
            hits.len(),
            2,
            "only agent a's chats, not the one open: {hits:?}"
        );
        assert!(
            hits.iter()
                .all(|h| h.session == *trip && h.title == "Trip" && !h.channel)
        );
        assert!(
            find("larnaca flig")
                .iter()
                .any(|h| h.cut.contains("[Lárnaca]")),
            "accents and prefixes"
        );
        // A reply changed in place is found by its new words only.
        db.put_message(
            trip,
            1,
            &Message::reply("Booked the taxi.", None, Outcome::Done),
        )
        .unwrap();
        assert_eq!(find("taxi").len(), 1);
        assert_eq!(find("noted").len(), 0);
        // Rewinding a chat, and deleting it, takes its words out.
        db.conn
            .execute(
                "DELETE FROM messages WHERE session_id = ?1 AND seq >= 1",
                [trip],
            )
            .unwrap();
        assert_eq!(find("taxi").len(), 0);
        db.delete_session(trip).unwrap();
        assert!(find("flight").is_empty());
    }

    #[test]
    fn an_agents_picture_is_saved_whether_it_came_with_the_app_or_from_the_person() {
        use crate::avatars::Avatar;
        let db = Store::in_memory(Vault::fixed([1; 32])).unwrap();
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(30, 20)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let own = Avatar::from_bytes("me.png", png.get_ref()).unwrap();
        let faces = [Some(Avatar::Preset("chef")), Some(own), None];
        let list: Vec<Agent> = faces
            .iter()
            .enumerate()
            .map(|(i, face)| {
                let mut a = Agent::blank(format!("a{i}"));
                a.name = format!("A{i}");
                a.avatar = face.clone();
                a
            })
            .collect();
        db.save_roster(&list).unwrap();
        let loaded: Vec<_> = db
            .load_agents()
            .unwrap()
            .into_iter()
            .map(|a| a.avatar)
            .collect();
        assert_eq!(loaded, faces);
        // Taking it off is saved too.
        let mut bare = list[0].clone();
        bare.avatar = None;
        db.save_agent(&bare, None, 0).unwrap();
        assert_eq!(db.load_agents().unwrap()[0].avatar, None);
    }

    #[test]
    fn an_agents_working_folder_is_saved_and_none_stays_none() {
        let db = Store::in_memory(Vault::fixed([1; 32])).unwrap();
        let (mut a, mut b) = (Agent::blank("a".into()), Agent::blank("b".into()));
        (a.name, b.name) = ("A".into(), "B".into());
        a.workdir = Some("/srv/project".into());
        a.trust_workdir = false;
        db.save_roster(&[a, b]).unwrap();
        let loaded = db.load_agents().unwrap();
        assert_eq!(loaded[0].workdir.as_deref(), Some("/srv/project"));
        assert_eq!(loaded[1].workdir, None);
        assert!(
            !loaded[0].trust_workdir && loaded[1].trust_workdir,
            "trusted unless turned off"
        );
        let mut a = loaded[0].clone();
        a.channel_topics = vec!["billing".into(), "refunds".into()];
        db.save_agent(&a, None, 0).unwrap();
        assert_eq!(
            db.load_agents().unwrap()[0].channel_topics,
            ["billing", "refunds"]
        );
        assert!(db.load_agents().unwrap()[0].blocked.is_empty());
        a.blocked = vec![crate::guard::Blocked::new(
            "~/taxes",
            crate::guard::blocked::Keep::Reading,
        )];
        db.save_agent(&a, None, 0).unwrap();
        assert_eq!(db.load_agents().unwrap()[0].blocked, a.blocked);
        assert_eq!(
            db.load_agents().unwrap()[0].approvals,
            crate::guard::Approvals::default()
        );
        a.approvals = crate::guard::Approvals {
            on: true,
            to: crate::guard::SendTo::Slack,
            tools: vec!["shell".into()],
        };
        db.save_agent(&a, None, 0).unwrap();
        assert_eq!(db.load_agents().unwrap()[0].approvals, a.approvals);
    }
}
