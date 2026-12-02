-- name: ListSessions :many
SELECT id, agent_id, title FROM sessions ORDER BY agent_id, position, rowid;

-- name: UpsertSession :exec
INSERT INTO sessions (id, agent_id, title, position) VALUES (?1, ?2, ?3, ?4)
ON CONFLICT (id) DO UPDATE SET
    agent_id = excluded.agent_id, title = excluded.title, position = excluded.position,
    updated_at = unixepoch();

-- name: DeleteSession :exec
DELETE FROM sessions WHERE id = ?1;

-- name: ListMessages :many
SELECT session_id, body FROM messages ORDER BY session_id, seq;

-- name: PutMessage :exec
INSERT INTO messages (session_id, seq, body) VALUES (?1, ?2, ?3)
ON CONFLICT (session_id, seq) DO UPDATE SET body = excluded.body;

-- name: SearchMessages :many
-- What agent ?2 and you said in its chats other than ?3 that matches ?1 (an FTS5 query), best
-- first: the chat, its title, the message's place in it, when it was said, a cut around the match,
-- who said it, and whether the chat is carried on from a channel.
SELECT k.session_id, s.title, k.seq, m.created_at,
    snippet(message_search, 0, '[', ']', '…', 32), json_extract(m.body, '$.type'),
    EXISTS (SELECT 1 FROM channel_chats c WHERE c.session_id = k.session_id)
FROM message_search
JOIN message_search_keys k ON k.row = message_search.rowid
JOIN sessions s ON s.id = k.session_id
JOIN messages m ON m.session_id = k.session_id AND m.seq = k.seq
WHERE message_search MATCH ?1 AND s.agent_id = ?2 AND s.id <> ?3
ORDER BY rank
LIMIT ?4;
