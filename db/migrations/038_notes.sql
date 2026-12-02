-- What agents were told to remember, each note approved by the person (see docs/memory.md). A
-- note belongs to one agent, or to every agent when `agent_id` is null. It keeps the chat and
-- message it came from; deleting that chat leaves the note.
CREATE TABLE notes (
    id         TEXT PRIMARY KEY,
    agent_id   TEXT REFERENCES agents (id) ON DELETE CASCADE,
    title      TEXT NOT NULL CHECK (length(trim(title)) > 0),
    -- When it applies, in the agent's words: "when posting on X".
    applies    TEXT NOT NULL DEFAULT '',
    body       TEXT NOT NULL DEFAULT '',
    session_id TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE INDEX notes_by_agent ON notes (agent_id, updated_at);
