//! The app's local SQLite store: settings, providers, agents, chats and their messages.
//!
//! The SQL lives in `db/`, laid out as `oido-core`'s sqlc project is: `db/migrations` for the
//! schema and `db/queries` for named statements (`-- name: GetAgent :one`). Rust has no sqlc, so
//! the typed functions here are hand-written over those files, and a test prepares every
//! statement against the migrated schema, so a query that no longer matches the tables fails
//! the build's tests rather than a user's launch.

use std::fmt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

use crate::vault::{self, Vault};

mod agents;
mod channels;
mod extensions;
mod mcp;
mod models;
mod notes;
mod providers;
mod runs;
mod schedules;
mod settings;
mod usage;
mod workflows;

pub use extensions::Setting;
pub use providers::Verified;
pub use usage::Counted;

#[derive(Debug)]
pub enum Error {
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Io(std::io::Error),
    /// The vault could not seal or open a key.
    Vault(vault::Error),
    /// A key was set for a provider that is not saved.
    NoSuchProvider(String),
    /// A saved subscription's tokens could not be read.
    BadCredential(String),
    /// A statement the code asks for is not in `db/queries`.
    MissingQuery(&'static str),
    /// A built-in extension was handed to the MCP servers' table, which is only for the person's own.
    NotStored(String),
    /// The file was made by a newer version of the app than this one.
    NewerSchema {
        found: i64,
        known: i64,
    },
    NoDataDir,
    /// An update's schema step left rows in this table pointing at nothing.
    BrokenReference(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "database error: {e}"),
            Self::Json(e) => write!(f, "stored data is not valid: {e}"),
            Self::Io(e) => write!(f, "could not prepare the data folder: {e}"),
            Self::Vault(e) => write!(f, "{e}"),
            Self::NoSuchProvider(id) => write!(f, "no saved provider {id} to keep a key for"),
            Self::BadCredential(id) => {
                write!(
                    f,
                    "the saved sign-in for {id} could not be read; sign in again"
                )
            }
            Self::MissingQuery(n) => write!(f, "no query named {n} in db/queries"),
            Self::NotStored(id) => write!(f, "{id} is built in and is not saved with the servers"),
            Self::NewerSchema { found, known } => {
                write!(
                    f,
                    "this data was made by a newer version (schema {found}, this app knows {known})"
                )
            }
            Self::NoDataDir => write!(f, "no data folder on this system"),
            Self::BrokenReference(t) => {
                write!(f, "an update left rows in {t} pointing at nothing")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

impl From<vault::Error> for Error {
    fn from(e: vault::Error) -> Self {
        Self::Vault(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Schema steps, in order. The file's `user_version` says how many have run.
const MIGRATIONS: [&str; 39] = [
    include_str!("../../db/migrations/001_init.sql"),
    include_str!("../../db/migrations/002_provider_keys.sql"),
    include_str!("../../db/migrations/003_models.sql"),
    include_str!("../../db/migrations/004_no_sample_agents.sql"),
    include_str!("../../db/migrations/005_runs.sql"),
    include_str!("../../db/migrations/006_agent_workdir.sql"),
    include_str!("../../db/migrations/007_workflows.sql"),
    include_str!("../../db/migrations/008_delegation.sql"),
    include_str!("../../db/migrations/009_mcp.sql"),
    include_str!("../../db/migrations/010_schedules.sql"),
    include_str!("../../db/migrations/011_run_trace.sql"),
    include_str!("../../db/migrations/012_usage.sql"),
    include_str!("../../db/migrations/013_dense_chat_positions.sql"),
    include_str!("../../db/migrations/014_context.sql"),
    include_str!("../../db/migrations/015_channels.sql"),
    include_str!("../../db/migrations/016_channel_names.sql"),
    include_str!("../../db/migrations/017_channel_agents.sql"),
    include_str!("../../db/migrations/018_guard_steps.sql"),
    include_str!("../../db/migrations/019_trust.sql"),
    include_str!("../../db/migrations/020_channel_topics.sql"),
    include_str!("../../db/migrations/021_provider_auth.sql"),
    include_str!("../../db/migrations/022_agent_avatar.sql"),
    include_str!("../../db/migrations/023_workflow_waits.sql"),
    include_str!("../../db/migrations/024_extensions.sql"),
    include_str!("../../db/migrations/025_agent_browse.sql"),
    include_str!("../../db/migrations/026_manage_tools.sql"),
    include_str!("../../db/migrations/027_manage_tools_name.sql"),
    include_str!("../../db/migrations/028_workflow_publish.sql"),
    include_str!("../../db/migrations/029_blocked_places.sql"),
    include_str!("../../db/migrations/030_agent_workflows.sql"),
    include_str!("../../db/migrations/031_run_worth.sql"),
    include_str!("../../db/migrations/032_skill_offers.sql"),
    include_str!("../../db/migrations/033_run_scores.sql"),
    include_str!("../../db/migrations/034_channel_log.sql"),
    include_str!("../../db/migrations/035_agent_approvals.sql"),
    include_str!("../../db/migrations/036_shared_workflows.sql"),
    include_str!("../../db/migrations/037_message_search.sql"),
    include_str!("../../db/migrations/038_notes.sql"),
    include_str!("../../db/migrations/039_workflow_pins.sql"),
];

const QUERY_FILES: [&str; 12] = [
    include_str!("../../db/queries/settings.sql"),
    include_str!("../../db/queries/providers.sql"),
    include_str!("../../db/queries/agents.sql"),
    include_str!("../../db/queries/sessions.sql"),
    include_str!("../../db/queries/runs.sql"),
    include_str!("../../db/queries/workflows.sql"),
    include_str!("../../db/queries/mcp.sql"),
    include_str!("../../db/queries/schedules.sql"),
    include_str!("../../db/queries/usage.sql"),
    include_str!("../../db/queries/channels.sql"),
    include_str!("../../db/queries/extensions.sql"),
    include_str!("../../db/queries/notes.sql"),
];

pub struct Store {
    conn: Connection,
    queries: Vec<(&'static str, &'static str)>,
    /// Seals what must not be readable in the file: provider keys.
    vault: Vault,
}

impl Store {
    /// The user's database: `$OIDO_DB` if set (`:memory:` for a throwaway one), else
    /// `oido.db` in the app's data folder.
    pub fn open_default() -> Result<Store> {
        match default_location()? {
            None => Store::in_memory(Vault::os()),
            Some(path) => Store::open(&path, Vault::os()),
        }
    }

    pub fn open(path: &Path, vault: Vault) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Store::init(Connection::open(path)?, vault)
    }

    /// The folder the database file is in; `None` for one in memory. What else Oido keeps beside
    /// the database (a WhatsApp session) goes here, so a copy elsewhere keeps its own.
    pub fn folder(&self) -> Option<PathBuf> {
        let path = self.conn.path().filter(|p| !p.is_empty())?;
        Path::new(path).parent().map(Path::to_path_buf)
    }

    pub fn in_memory(vault: Vault) -> Result<Store> {
        Store::init(Connection::open_in_memory()?, vault)
    }

    fn init(conn: Connection, vault: Vault) -> Result<Store> {
        // Foreign keys are off by default in SQLite, and the cascades depend on them.
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; \
             PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 3000;",
        )?;
        migrate(&conn)?;
        Ok(Store {
            conn,
            queries: parse_queries(),
            vault,
        })
    }

    fn sql(&self, name: &'static str) -> Result<&'static str> {
        self.queries
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, sql)| *sql)
            .ok_or(Error::MissingQuery(name))
    }
}

/// Where [`Store::open_default`] keeps the user's database; `None` for a throwaway one in memory.
pub fn default_location() -> Result<Option<PathBuf>> {
    match std::env::var("OIDO_DB") {
        Ok(p) if p == ":memory:" => Ok(None),
        Ok(p) => Ok(Some(PathBuf::from(p))),
        Err(_) => default_path().map(Some),
    }
}

/// The folder the user's database is in; `None` for a throwaway one in memory.
pub fn data_dir() -> Option<PathBuf> {
    default_location()
        .ok()
        .flatten()
        .and_then(|db| db.parent().map(PathBuf::from))
}

fn default_path() -> Result<PathBuf> {
    Ok(dirs::data_dir()
        .ok_or(Error::NoDataDir)?
        .join("oido-desktop")
        .join("oido.db"))
}

/// The first line of a migration that must run with foreign keys off.
const FOREIGN_KEYS_OFF: &str = "-- foreign_keys: off";

fn migrate(conn: &Connection) -> Result<()> {
    let found: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let known = MIGRATIONS.len() as i64;
    if found > known {
        return Err(Error::NewerSchema { found, known });
    }
    if found > 0 && found < known {
        back_up(conn, found)?;
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(found as usize) {
        // A step that copies a table others point at runs with foreign keys off, or dropping the
        // old table would delete what points at it. The switch is a no-op inside a transaction,
        // so it goes around one, and the rows are checked before the step lands.
        let rebuild = sql.starts_with(FOREIGN_KEYS_OFF);
        if rebuild {
            conn.pragma_update(None, "foreign_keys", false)?;
        }
        // A step and its version bump land together or not at all.
        let tx = conn.unchecked_transaction()?;
        let step = (|| {
            tx.execute_batch(sql)?;
            if rebuild {
                let broken: Option<String> = tx
                    .query_row("PRAGMA foreign_key_check", [], |r| r.get(0))
                    .optional()?;
                if let Some(table) = broken {
                    return Err(Error::BrokenReference(table));
                }
            }
            tx.pragma_update(None, "user_version", i as i64 + 1)?;
            Ok(())
        })();
        let done = step.and_then(|()| Ok(tx.commit()?));
        if rebuild {
            conn.pragma_update(None, "foreign_keys", true)?;
        }
        done?;
    }
    Ok(())
}

/// Copies the file to `oido.db.bak-v<found>` beside it before an update's schema steps run, so a
/// step that loses data can be undone by hand. One copy is kept: older ones are removed once this
/// one is written. A copy already there for this version (an earlier try that stopped) is kept as
/// it is. Nothing to do for a database in memory.
///
/// # Errors
///
/// The copy could not be made (a full disk, say). The steps do not run without one.
fn back_up(conn: &Connection, found: i64) -> Result<()> {
    let Some(db) = conn.path().filter(|p| !p.is_empty()).map(PathBuf::from) else {
        return Ok(());
    };
    let Some(name) = db.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    let prefix = format!("{name}.bak-v");
    let copy = db.with_file_name(format!("{prefix}{found}"));
    if !copy.exists() {
        conn.execute("VACUUM INTO ?1", [copy.to_string_lossy()])?;
    }
    let Some(dir) = db.parent() else {
        return Ok(());
    };
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        let older = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&prefix));
        if older
            && path != copy
            && let Err(e) = std::fs::remove_file(&path)
        {
            eprintln!(
                "oido: could not remove the old copy {}: {e}",
                path.display()
            );
        }
    }
    Ok(())
}

/// Splits the query files on their `-- name: Name :kind` lines. Comment lines left at the end of
/// a statement are harmless to SQLite.
fn parse_queries() -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    for file in QUERY_FILES {
        for chunk in file.split("-- name: ").skip(1) {
            let (head, body) = chunk.split_once('\n').unwrap_or((chunk, ""));
            if let Some(name) = head.split_whitespace().next() {
                out.push((name, body.trim()));
            }
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::agents::Agent;
    use crate::credentials::Tokens;
    use crate::demo::sample_agents;
    use crate::model::{AgentStatus, chat};
    use crate::providers;

    /// A throwaway store whose vault has a fixed key: tests never touch a real keyring.
    pub(crate) fn mem() -> Store {
        Store::in_memory(Vault::fixed([1; 32])).unwrap()
    }

    pub(crate) fn idle(mut a: Agent) -> Agent {
        a.status = AgentStatus::Idle;
        a.subagents = a.subagents.into_iter().map(idle).collect();
        a
    }

    #[test]
    fn every_query_prepares_against_the_migrated_schema() {
        let s = mem();
        assert!(
            s.queries.len() >= 14,
            "the query files were parsed: {}",
            s.queries.len()
        );
        for (name, sql) in &s.queries {
            s.conn
                .prepare(sql)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn migrations_run_once_and_a_reopened_file_keeps_its_data() {
        let dir = std::env::temp_dir().join(format!("oido-store-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nested").join("oido.db");
        {
            let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
            s.set_setting("theme", &"dark").unwrap();
        }
        let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        let version: i64 = s
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        assert_eq!(
            s.setting::<String>("theme").unwrap().as_deref(),
            Some("dark")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_database_from_a_newer_app_is_refused_not_misread() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        assert!(matches!(
            Store::init(conn, Vault::fixed([1; 32])),
            Err(Error::NewerSchema { found: 99, .. })
        ));
    }

    #[test]
    fn settings_round_trip_any_json_and_can_be_removed() {
        let s = mem();
        assert_eq!(s.setting::<Vec<u32>>("n").unwrap(), None);
        s.set_setting("n", &vec![1, 2, 3]).unwrap();
        s.set_setting("n", &vec![4]).unwrap();
        assert_eq!(s.setting::<Vec<u32>>("n").unwrap(), Some(vec![4]));
        s.delete_setting("n").unwrap();
        assert_eq!(s.setting::<Vec<u32>>("n").unwrap(), None);
    }

    #[test]
    fn providers_round_trip_in_order() {
        let s = mem();
        let mut p = providers::init();
        p.list[0].connected = true;
        p.list[0].key_masked = Some("sk-…7890".into());
        s.save_providers(&p.list).unwrap();
        let back = s.load_providers().unwrap();
        assert_eq!(back.len(), p.list.len());
        for (a, b) in p.list.iter().zip(&back) {
            assert_eq!(
                (
                    &a.id,
                    &a.label,
                    a.connected,
                    &a.key_masked,
                    &a.base_url,
                    a.custom
                ),
                (
                    &b.id,
                    &b.label,
                    b.connected,
                    &b.key_masked,
                    &b.base_url,
                    b.custom
                )
            );
            assert_eq!(a.color, b.color, "the brand colour comes back from the id");
        }
        let kept: Vec<_> = p
            .list
            .iter()
            .filter(|x| x.id != "openai")
            .cloned()
            .collect();
        s.replace_providers(&kept, None).unwrap();
        assert_eq!(s.load_providers().unwrap().len(), p.list.len() - 1);
    }

    #[test]
    fn the_whole_roster_round_trips_with_teams_chats_and_messages() {
        let s = mem();
        let mut before: Vec<Agent> = sample_agents().into_iter().map(idle).collect();
        before[0].workflows = vec!["w1".into(), "w2".into()];
        s.save_roster(&before).unwrap();
        let after = s.load_agents().unwrap();
        assert_eq!(after, before);
        assert_eq!(
            after[1].subagents.len(),
            1,
            "the team came back under its agent"
        );
    }

    #[test]
    fn a_team_member_cannot_have_a_team_and_an_agent_with_one_cannot_join_another() {
        let s = mem();
        s.save_roster(&sample_agents().into_iter().map(idle).collect::<Vec<_>>())
            .unwrap();
        let mut deep = idle(sample_agents().remove(2));
        deep.id = "deep".into();
        assert!(
            s.save_agent(&deep, Some("reviewer"), 0).is_err(),
            "a third level is refused"
        );
        let mut forge = idle(sample_agents().remove(1));
        forge.id = "forge".into();
        assert!(
            s.save_agent(&forge, Some("atlas"), 0).is_err(),
            "an agent with a team cannot become a member"
        );
    }

    #[test]
    fn deleting_an_agent_takes_its_team_chats_and_messages_with_it() {
        let s = mem();
        s.save_roster(&sample_agents().into_iter().map(idle).collect::<Vec<_>>())
            .unwrap();
        s.delete_agent("forge").unwrap();
        let left = s.load_agents().unwrap();
        assert!(
            left.iter()
                .all(|a| a.id != "forge" && a.subagents.iter().all(|m| m.id != "reviewer"))
        );
        let rows: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM sessions WHERE agent_id = 'forge'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn messages_are_appended_and_a_changed_one_is_replaced_in_place() {
        use crate::model::Message;
        let s = mem();
        let mut a = idle(sample_agents().remove(2));
        a.sessions = vec![chat("One", vec![])];
        let id = a.sessions[0].id.clone();
        s.save_roster(&[a.clone()]).unwrap();
        s.put_message(&id, 0, &Message::User("hi".into())).unwrap();
        s.put_message(&id, 1, &Message::Divider("Context cleared".into()))
            .unwrap();
        s.put_message(&id, 0, &Message::User("hi there".into()))
            .unwrap();
        let back = &s.load_agents().unwrap()[0];
        assert_eq!(
            back.sessions[0].messages,
            vec![
                Message::User("hi there".into()),
                Message::Divider("Context cleared".into())
            ]
        );
    }

    fn with_providers(s: &Store) {
        s.save_providers(&providers::init().list).unwrap();
    }

    /// The sample providers with `ids` connected.
    fn connected_list(ids: &[&str]) -> Vec<providers::Provider> {
        let mut list = providers::init().list;
        for p in &mut list {
            p.connected = ids.contains(&p.id.as_str());
        }
        list
    }

    /// Saves the sample providers, connects each of `keys`, and stores its sealed key, as the app does.
    fn keyed(s: &Store, keys: &[(&str, &str)]) {
        let ids: Vec<&str> = keys.iter().map(|(id, _)| *id).collect();
        let list = connected_list(&ids);
        s.save_providers(&list).unwrap();
        for (id, key) in keys {
            let sealed = s.seal_provider_key(id, key).unwrap();
            let verified = Verified {
                id,
                sealed: Some(&sealed),
                models: &[],
                fetched_at: 0,
            };
            s.replace_providers(&list, Some(verified)).unwrap();
        }
    }

    /// Every byte of the database and its write-ahead log.
    fn bytes_on_disk(path: &Path) -> Vec<u8> {
        let mut all = std::fs::read(path).unwrap();
        for suffix in ["-wal", "-shm"] {
            if let Ok(more) = std::fs::read(format!("{}{suffix}", path.display())) {
                all.extend(more);
            }
        }
        all
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    }

    #[test]
    fn a_provider_key_is_not_readable_anywhere_in_the_file_and_opens_again_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("oido-key-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("oido.db");
        let key = "sk-live-1234567890-abcdef";
        {
            let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
            keyed(&s, &[("openai", key)]);
            assert_eq!(&*s.provider_key("openai").unwrap().unwrap(), key);
        }
        let on_disk = bytes_on_disk(&path);
        assert!(
            !contains(&on_disk, key)
                && !contains(&on_disk, "abcdef")
                && !contains(&on_disk, "sk-live"),
            "no part of the key is in the file"
        );

        let again = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        assert_eq!(
            &*again.provider_key("openai").unwrap().unwrap(),
            key,
            "it opens after a restart"
        );
        assert!(
            again.provider_key("anthropic").unwrap().is_none(),
            "a provider with no key has none"
        );
        drop(again);

        let other = Store::open(&path, Vault::fixed([2; 32])).unwrap();
        assert!(
            matches!(
                other.provider_key("openai"),
                Err(Error::Vault(vault::Error::Unreadable))
            ),
            "another master key cannot open it"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_key_needs_a_saved_provider_and_an_unreachable_keyring_stores_nothing() {
        let s = mem();
        assert!(matches!(
            s.replace_providers(
                &[],
                Some(Verified {
                    id: "openai",
                    sealed: Some(b"x"),
                    models: &[],
                    fetched_at: 0
                })
            ),
            Err(Error::NoSuchProvider(_))
        ));
        let down = Store::in_memory(Vault::unavailable()).unwrap();
        with_providers(&down);
        assert!(matches!(
            down.seal_provider_key("openai", "sk-1"),
            Err(Error::Vault(vault::Error::Unavailable(_)))
        ));
        assert!(
            down.provider_key("openai").unwrap().is_none(),
            "nothing was stored"
        );
    }

    #[test]
    fn a_key_moved_to_another_providers_row_does_not_open() {
        let s = mem();
        keyed(&s, &[("openai", "sk-1")]);
        s.conn
            .execute(
                "UPDATE providers SET api_key_enc = (SELECT api_key_enc FROM providers WHERE id = 'openai') WHERE id = 'anthropic'",
                [],
            )
            .unwrap();
        assert!(matches!(
            s.provider_key("anthropic"),
            Err(Error::Vault(vault::Error::Unreadable))
        ));
    }

    #[test]
    fn a_key_stays_with_a_connected_provider_and_goes_when_it_is_removed_or_disconnected() {
        let s = mem();
        keyed(
            &s,
            &[("openai", "sk-1"), ("gemini", "sk-2"), ("kimi", "sk-3")],
        );
        // gemini is removed, kimi is signed out, openai stays connected
        let mut list = connected_list(&["openai", "kimi"]);
        list.retain(|p| p.id != "gemini");
        list.iter_mut().find(|p| p.id == "kimi").unwrap().connected = false;
        s.replace_providers(&list, None).unwrap();
        assert_eq!(
            &*s.provider_key("openai").unwrap().unwrap(),
            "sk-1",
            "a connected provider keeps its key"
        );
        assert!(
            s.provider_key("gemini").unwrap().is_none(),
            "a removed provider took its key with it"
        );
        assert!(
            s.provider_key("kimi").unwrap().is_none(),
            "a signed-out provider holds no key"
        );
    }

    #[test]
    fn a_subscription_is_kept_as_sealed_tokens_and_read_back_as_one() {
        let s = mem();
        let tokens = Tokens {
            access_token: "sk-ant-oat-1".into(),
            refresh_token: "refresh-1".into(),
            expires_at: 1_700_000_000,
        };
        let mut list = connected_list(&["anthropic"]);
        let p = list.iter_mut().find(|p| p.id == "anthropic").unwrap();
        p.auth = providers::ProviderAuth::Subscription;
        let sealed = s
            .seal_provider_key("anthropic", &tokens.json().unwrap())
            .unwrap();
        let verified = Verified {
            id: "anthropic",
            sealed: Some(&sealed),
            models: &[],
            fetched_at: 0,
        };
        s.replace_providers(&list, Some(verified)).unwrap();

        let credential = s.provider_credential("anthropic").unwrap().unwrap();
        assert!(credential.is_subscription());
        assert_eq!(credential.token(), "sk-ant-oat-1");
        assert!(
            s.provider_key("anthropic").unwrap().is_none(),
            "a subscription is not a key"
        );
        assert_eq!(s.subscription_tokens("anthropic").unwrap(), Some(tokens));

        // A refresh replaces the pair, and the row stays a subscription either way.
        let fresh = Tokens {
            access_token: "sk-ant-oat-2".into(),
            refresh_token: "refresh-2".into(),
            expires_at: 1_700_003_600,
        };
        s.save_subscription_tokens("anthropic", &fresh).unwrap();
        assert_eq!(
            s.provider_credential("anthropic").unwrap().unwrap().token(),
            "sk-ant-oat-2"
        );
        assert_eq!(s.subscription_tokens("anthropic").unwrap(), Some(fresh));

        // A stored value that is not tokens says so, rather than being sent as a key.
        let broken = s.seal_provider_key("anthropic", "not tokens").unwrap();
        let verified = Verified {
            id: "anthropic",
            sealed: Some(&broken),
            models: &[],
            fetched_at: 0,
        };
        s.replace_providers(&list, Some(verified)).unwrap();
        assert!(matches!(
            s.provider_credential("anthropic"),
            Err(Error::BadCredential(_))
        ));
    }

    #[test]
    fn a_provider_and_its_key_are_written_together_or_not_at_all() {
        let s = mem();
        with_providers(&s);
        let list = connected_list(&["openai"]);
        // the key's provider is not in the list, so the whole write is refused and none of it lands
        let sealed = s.seal_provider_key("nope", "sk-1").unwrap();
        assert!(
            s.replace_providers(
                &list,
                Some(Verified {
                    id: "nope",
                    sealed: Some(&sealed),
                    models: &[],
                    fetched_at: 0
                })
            )
            .is_err()
        );
        assert!(
            s.load_providers().unwrap().iter().all(|p| !p.connected),
            "the provider was not saved as connected"
        );
    }

    #[test]
    fn a_connect_that_was_cut_short_is_found() {
        let s = mem();
        s.save_providers(&connected_list(&["openrouter"])).unwrap();
        assert_eq!(
            s.connected_without_key().unwrap(),
            vec!["openrouter".to_owned()]
        );
        keyed(&s, &[("openrouter", "sk-1")]);
        assert!(s.connected_without_key().unwrap().is_empty());
    }

    #[test]
    fn migrating_an_older_database_clears_sample_providers_that_had_no_key() {
        let dir = std::env::temp_dir().join(format!("oido-mig-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oido.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.execute_batch(
                "INSERT INTO providers (id, label, custom, connected, key_hint) VALUES ('anthropic', 'Anthropic', 0, 1, 'sk-…a91f');
                 INSERT INTO providers (id, label, custom, connected, base_url) VALUES ('llama-server:runpod', 'RunPod Llama 70B', 1, 1, 'https://llama.example.net/v1');
                 INSERT INTO providers (id, label, custom, connected, base_url) VALUES ('llama-server:mine', 'Mine', 1, 1, 'http://localhost:8080/v1');
                 ",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
        }
        let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        let list = s.load_providers().unwrap();
        assert!(
            !list.iter().find(|p| p.id == "anthropic").unwrap().connected,
            "a connection with no key was not real"
        );
        assert!(
            list.iter().all(|p| p.id != "llama-server:runpod"),
            "the sample server is gone"
        );
        assert!(
            list.iter().any(|p| p.id == "llama-server:mine"),
            "a server someone really added stays"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrating_keeps_recorded_runs_and_names_them_after_their_message() {
        let dir = std::env::temp_dir().join(format!("oido-mig11-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oido.db");
        {
            let conn = Connection::open(&path).unwrap();
            for sql in &MIGRATIONS[..10] {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute_batch(
                "INSERT INTO runs (id, agent_id, agent_name, session_id, model_provider, model, status, started_at)
                 VALUES ('r', 'a', 'Atlas', 's', 'openai', 'gpt-x', 'ok', 4102444800);
                 INSERT INTO run_steps (run_id, seq, kind, output, started_at)
                 VALUES ('r', 1, 'system', 'Be brief.', 4102444800),
                        ('r', 2, 'user', '  Sum the files' || char(10) || 'in src', 4102444800),
                        ('r', 3, 'llm', 'Done.', 4102444800);",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 10).unwrap();
        }
        let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        let runs = s.list_runs(10).unwrap();
        assert_eq!(runs[0].title, "Sum the files");
        assert_eq!((runs[0].calls, runs[0].tools), (1, 0));
        let steps = s.list_steps("r").unwrap();
        assert_eq!(steps.len(), 3, "every step is kept");
        assert_eq!(steps[2].output.as_deref(), Some("Done."));
        assert_eq!(
            steps[2].at_ms, None,
            "old steps have no timing within the run"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrating_keeps_the_usage_history_and_lets_summaries_be_counted() {
        let dir = std::env::temp_dir().join(format!("oido-mig14-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oido.db");
        {
            let conn = Connection::open(&path).unwrap();
            for sql in &MIGRATIONS[..13] {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute_batch(
                "INSERT INTO usage_daily (day, provider, model, agent_id, agent_name, source, calls, input_tokens)
                 VALUES ('2026-11-01', 'openai', 'gpt-x', 'a', 'Atlas', 'chat', 3, 900);",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 13).unwrap();
        }
        let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        let model = crate::models::ModelRef::new("openai", "gpt-x");
        let who = |source| super::usage::Counted {
            model: &model,
            agent_id: "a",
            agent_name: "Atlas",
            source,
        };
        let one = crate::usage::Totals {
            calls: 1,
            ..crate::usage::Totals::default()
        };
        s.add_usage(4_102_444_800, &who(crate::usage::Source::Compaction), &one)
            .unwrap();
        let rows = s.usage(None).unwrap();
        assert!(
            rows.iter()
                .any(|r| r.day == "2026-11-01" && r.totals.calls == 3 && r.totals.input == 900),
            "the history is kept: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| r.source == crate::usage::Source::Compaction)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrating_closes_the_gaps_closed_chats_left_keeping_the_tabs_in_order() {
        let dir = std::env::temp_dir().join(format!("oido-mig13-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oido.db");
        {
            let conn = Connection::open(&path).unwrap();
            for sql in &MIGRATIONS[..12] {
                conn.execute_batch(sql).unwrap();
            }
            // Four tabs, the first two closed (gap at 0 and 1), then a new one saved at its index
            // 2, tying with c. The open tab, index 2, is d.
            conn.execute_batch(
                "INSERT INTO agents (id, name, active_session) VALUES ('a', 'Atlas', 2);
                 INSERT INTO sessions (id, agent_id, position) VALUES ('c', 'a', 2), ('d', 'a', 3), ('e', 'a', 2);",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 12).unwrap();
        }
        let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        let ids = |s: &Store| -> Vec<String> {
            s.load_agents().unwrap()[0]
                .sessions
                .iter()
                .map(|c| c.id.clone())
                .collect()
        };
        let before = ids(&s);
        assert_eq!(before, ["c", "e", "d"], "the order they loaded in is kept");
        let agent = &s.load_agents().unwrap()[0];
        assert_eq!(agent.chat().id, "d", "and so is the open tab");
        // A new chat saved at its index now lands after the others.
        s.save_session("a", &chat("f", vec![]), 3).unwrap();
        assert_eq!(ids(&s).len(), 4);
        assert_eq!(&ids(&s)[..3], before, "a new chat does not cut in");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A database migrated up to `steps`, then `sql`, then opened (running the rest).
    fn migrated_from(steps: usize, sql: &str) -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("oido-mig-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oido.db");
        {
            let conn = Connection::open(&path).unwrap();
            for step in &MIGRATIONS[..steps] {
                conn.execute_batch(step).unwrap();
            }
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", steps as i64)
                .unwrap();
        }
        let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        (dir, s)
    }

    #[test]
    fn an_update_copies_the_file_before_its_steps_and_keeps_one_copy() {
        let dir = std::env::temp_dir().join(format!("oido-bak-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oido.db");
        {
            let conn = Connection::open(&path).unwrap();
            for step in &MIGRATIONS[..33] {
                conn.execute_batch(step).unwrap();
            }
            conn.execute_batch("INSERT INTO settings (key, value) VALUES ('k', '\"v\"');")
                .unwrap();
            conn.pragma_update(None, "user_version", 33).unwrap();
        }
        let stale = dir.join("oido.db.bak-v30");
        std::fs::write(&stale, b"an older update's copy").unwrap();

        drop(Store::open(&path, Vault::fixed([1; 32])).unwrap());

        let copy = Connection::open(dir.join("oido.db.bak-v33")).unwrap();
        let version: i64 = copy
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(
            version, 33,
            "the copy is the file as it was before the steps"
        );
        let kept: String = copy
            .query_row("SELECT value FROM settings WHERE key = 'k'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kept, "\"v\"");
        assert!(!stale.exists(), "only the newest copy is kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrating_keeps_the_managing_tools_on_agents_made_before_but_not_on_team_members() {
        // What migration 26 gave agents made before: the tools are every agent's now, but a saved
        // list still names them.
        const MANAGE: [&str; 3] = [
            crate::schedule::tool::NAME,
            crate::mcp::tool::NAME,
            crate::agent_tool::NAME,
        ];
        let mcp = crate::mcp::tool::NAME;
        let (dir, s) = migrated_from(
            25,
            &format!(
                r#"INSERT INTO agents (id, name, tools) VALUES ('a', 'Atlas', '["mcp__x__y", "{mcp}"]');
                   INSERT INTO agents (id, parent_id, name) VALUES ('m', 'a', 'Mia');"#
            ),
        );
        let agents = s.load_agents().unwrap();
        let mut want = vec!["mcp__x__y".to_owned(), mcp.to_owned()];
        want.extend(
            MANAGE
                .iter()
                .filter(|t| **t != mcp)
                .map(|t| (*t).to_owned()),
        );
        assert_eq!(agents[0].tools, want, "added once each, after what it had");
        for m in MANAGE {
            assert!(agents[0].tools.iter().any(|t| t == m), "{m}");
        }
        assert!(agents[0].subagents[0].tools.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrating_lists_each_workflow_on_its_old_owner_and_keeps_its_runs_and_schedules() {
        let (dir, s) = migrated_from(
            35,
            r#"INSERT INTO agents (id, name, workflows) VALUES
                 ('a', 'Atlas', '["w3"]'), ('b', 'Bea', '[]'), ('c', 'Cy', '[]');
               INSERT INTO workflows (id, agent_id, name, definition, created_at) VALUES
                 ('w1', 'a', 'Daily', '{"steps":[]}', 1),
                 ('w2', 'b', 'daily', '{"steps":[]}', 2),
                 ('w3', 'b', 'Tidy', '{"steps":[]}', 3);
               INSERT INTO workflow_runs (id, workflow_id, started_by, status, started_at)
                 VALUES ('r1', 'w2', 'you', 'succeeded', 5);
               INSERT INTO schedules (id, agent_id, workflow_id, name, timing)
                 VALUES ('s1', 'b', 'w2', 'Every day', '{"once": 9}');"#,
        );
        let agents = s.load_agents().unwrap();
        let listed = |id: &str| -> Vec<String> {
            let mut w = agents
                .iter()
                .find(|a| a.id == id)
                .unwrap()
                .workflows
                .clone();
            w.sort();
            w
        };
        assert_eq!(
            listed("a"),
            ["w1", "w3"],
            "its own beside the one it had added"
        );
        assert_eq!(listed("b"), ["w2", "w3"]);
        assert!(listed("c").is_empty(), "an agent that had none lists none");
        let names: Vec<(String, String)> = s
            .list_workflows()
            .unwrap()
            .into_iter()
            .map(|w| (w.id, w.name))
            .collect();
        assert!(names.contains(&("w1".into(), "Daily".into())));
        assert!(
            names.contains(&("w2".into(), "daily 2".into())),
            "{names:?}"
        );
        let runs = s.list_workflow_runs("w2", 10).unwrap();
        assert_eq!(runs.len(), 1, "the copy keeps its runs");
        assert_eq!(runs[0].agent_id.as_deref(), Some("b"), "with who ran it");
        assert_eq!(s.list_schedules().unwrap().len(), 1, "and its schedule");

        s.delete_agent("a").unwrap();
        assert_eq!(
            s.list_workflows().unwrap().len(),
            3,
            "an agent's going leaves them"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_managing_tool_saved_by_the_wrong_name_gets_its_real_one_once() {
        let (dir, s) = migrated_from(
            26,
            r#"INSERT INTO agents (id, name, tools) VALUES
                 ('a', 'Atlas', '["browser", "schedule", "mcp", "agents"]'),
                 ('b', 'Bea', '["mcp", "mcp_servers"]'),
                 ('c', 'Cy', '["mcp__x__y"]');"#,
        );
        let tools: Vec<Vec<String>> = s
            .load_agents()
            .unwrap()
            .into_iter()
            .map(|a| a.tools)
            .collect();
        assert_eq!(
            tools,
            [
                vec!["browser", "schedule", "mcp_servers", "agents"],
                vec!["mcp_servers"],
                vec!["mcp__x__y"],
            ]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The whole real stack: a database file, the real keyring, and a restart. Run with
    /// `cargo test -- --ignored`; it uses its own keyring entry and removes it.
    #[test]
    #[ignore = "needs a running Secret Service (gnome-keyring or kwallet)"]
    fn a_key_survives_a_restart_through_the_real_keyring() {
        let account = format!("test-store-key-{}", uuid::Uuid::new_v4());
        let dir = std::env::temp_dir().join(format!("oido-real-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("oido.db");
        {
            let s = Store::open(&path, Vault::os_account(&account)).unwrap();
            keyed(&s, &[("openai", "sk-live-real-keyring-1234")]);
        }
        assert!(!contains(&bytes_on_disk(&path), "real-keyring"));
        let s = Store::open(&path, Vault::os_account(&account)).unwrap();
        assert_eq!(
            &*s.provider_key("openai").unwrap().unwrap(),
            "sk-live-real-keyring-1234"
        );
        Vault::forget_os_account(&account);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrating_removes_the_sample_agents_and_their_chats_but_keeps_agents_you_made() {
        let dir = std::env::temp_dir().join(format!("oido-mig4-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oido.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
            for step in &MIGRATIONS[..3] {
                conn.execute_batch(step).unwrap();
            }
            conn.execute_batch(
                "INSERT INTO agents (id, parent_id, name) VALUES ('atlas', NULL, 'Atlas');
                 INSERT INTO agents (id, parent_id, name) VALUES ('fact-checker', 'atlas', 'fact-checker');
                 INSERT INTO agents (id, parent_id, name) VALUES ('my-own-agent', NULL, 'Billing helper');
                 INSERT INTO sessions (id, agent_id, title) VALUES ('s-sample', 'atlas', 'Monday brief');
                 INSERT INTO sessions (id, agent_id, title) VALUES ('s-mine', 'my-own-agent', 'New chat');
                 INSERT INTO messages (session_id, seq, body) VALUES ('s-sample', 0, '{\"type\":\"user\",\"data\":\"hi\"}');
                 INSERT INTO messages (session_id, seq, body) VALUES ('s-mine', 0, '{\"type\":\"user\",\"data\":\"real\"}');
                 INSERT INTO settings (key, value) VALUES ('agents.selected', '{\"id\":\"atlas\",\"parent\":null}');",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 3).unwrap();
        }
        let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        let agents = s.load_agents().unwrap();
        assert_eq!(
            agents.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            vec!["Billing helper"],
            "only the agent you made is left"
        );
        assert_eq!(
            agents[0].sessions[0].messages.len(),
            1,
            "with its chat and message"
        );
        let orphans: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM sessions WHERE agent_id IN ('atlas', 'fact-checker')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0, "the samples' chats went with them");
        assert!(
            s.setting::<crate::agents::Target>("agents.selected")
                .unwrap()
                .is_none(),
            "a selection that pointed at a sample is cleared"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_selection_of_your_own_agent_survives_the_migration() {
        let dir = std::env::temp_dir().join(format!("oido-mig4b-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oido.db");
        {
            let conn = Connection::open(&path).unwrap();
            for step in &MIGRATIONS[..3] {
                conn.execute_batch(step).unwrap();
            }
            conn.execute_batch(
                "INSERT INTO agents (id, name) VALUES ('my-own-agent', 'Billing helper');
                 INSERT INTO settings (key, value) VALUES ('agents.selected', '{\"id\":\"my-own-agent\",\"parent\":null}');",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 3).unwrap();
        }
        let s = Store::open(&path, Vault::fixed([1; 32])).unwrap();
        let kept = s
            .setting::<crate::agents::Target>("agents.selected")
            .unwrap()
            .unwrap();
        assert_eq!(kept.id, "my-own-agent");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
