//! What agents were told to remember (see [`crate::notes`]).

use super::{Result, Store};
use crate::notes::Note;

impl Store {
    /// Every note, oldest first.
    pub fn notes(&self) -> Result<Vec<Note>> {
        let mut stmt = self.conn.prepare_cached(self.sql("ListNotes")?)?;
        let rows = stmt.query_map([], |r| {
            Ok(Note {
                id: r.get(0)?,
                agent: r.get(1)?,
                title: r.get(2)?,
                applies: r.get(3)?,
                body: r.get(4)?,
                session: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Adds `n`, or changes the note with its id.
    pub fn put_note(&self, n: &Note) -> Result<()> {
        self.conn
            .prepare_cached(self.sql("PutNote")?)?
            .execute((&n.id, &n.agent, &n.title, &n.applies, &n.body, &n.session))?;
        Ok(())
    }

    pub fn delete_note(&self, id: &str) -> Result<()> {
        self.conn
            .prepare_cached(self.sql("DeleteNote")?)?
            .execute([id])?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::agents::Agent;
    use crate::notes::Note;
    use crate::store::Store;
    use crate::vault::Vault;

    #[test]
    fn notes_round_trip_change_in_place_and_go_with_their_agent() {
        let db = Store::in_memory(Vault::fixed([1; 32])).unwrap();
        let mut a = Agent::blank("a".into());
        a.name = "A".into();
        db.save_roster(std::slice::from_ref(&a)).unwrap();
        let mine = Note {
            id: "n1".into(),
            agent: Some("a".into()),
            title: "Work calendar".into(),
            applies: "when booking".into(),
            body: String::new(),
            session: Some("gone".into()),
            updated_at: 0,
        };
        let shared = Note {
            id: "n2".into(),
            agent: None,
            title: "Name is Dj".into(),
            ..mine.clone()
        };
        db.put_note(&mine).unwrap();
        db.put_note(&shared).unwrap();
        db.put_note(&Note {
            title: "Home calendar".into(),
            ..mine.clone()
        })
        .unwrap();
        let back = db.notes().unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(
            back.iter().find(|n| n.id == "n1").unwrap().title,
            "Home calendar"
        );
        db.delete_agent("a").unwrap();
        let left: Vec<String> = db.notes().unwrap().into_iter().map(|n| n.id).collect();
        assert_eq!(
            left,
            ["n2"],
            "an agent's notes go with it; shared ones stay"
        );
        db.delete_note("n2").unwrap();
        assert!(db.notes().unwrap().is_empty());
    }
}
