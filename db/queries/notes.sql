-- name: ListNotes :many
SELECT id, agent_id, title, applies, body, session_id, updated_at FROM notes ORDER BY updated_at, rowid;

-- name: PutNote :exec
INSERT INTO notes (id, agent_id, title, applies, body, session_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
ON CONFLICT (id) DO UPDATE SET
    agent_id = excluded.agent_id, title = excluded.title, applies = excluded.applies,
    body = excluded.body, session_id = excluded.session_id, updated_at = unixepoch();

-- name: DeleteNote :exec
DELETE FROM notes WHERE id = ?1;
