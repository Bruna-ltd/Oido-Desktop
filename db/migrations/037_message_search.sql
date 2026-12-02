-- Full-text search over what was said in every chat, for the `recall` tool (see docs/memory.md).
-- Only words a person or an agent wrote are kept: your messages, the agent's replies and the
-- summaries written to make room. Tool calls and their output are not.

-- The words of each message, from its JSON (the `Message` type, tagged by `type`). A message you
-- wrote with nothing attached is a bare string; one with attachments keeps its words in `text`.
CREATE VIEW message_texts AS
SELECT session_id, seq, text FROM (
    SELECT session_id, seq,
        CASE json_extract(body, '$.type')
            WHEN 'user' THEN CASE json_type(body, '$.data')
                WHEN 'text' THEN json_extract(body, '$.data')
                ELSE json_extract(body, '$.data.text')
            END
            WHEN 'assistant' THEN json_extract(body, '$.data.text')
            WHEN 'summary' THEN json_extract(body, '$.data.text')
        END AS text
    FROM messages
)
WHERE text IS NOT NULL AND trim(text) <> '';

-- The search index's row for each message: `messages` has no rowid of its own to key it by.
CREATE TABLE message_search_keys (
    row        INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    UNIQUE (session_id, seq)
) STRICT;

CREATE VIRTUAL TABLE message_search USING fts5(text, tokenize = 'unicode61 remove_diacritics 2');

CREATE TRIGGER message_search_on_insert AFTER INSERT ON messages
BEGIN
    INSERT INTO message_search_keys (session_id, seq)
    SELECT session_id, seq FROM message_texts WHERE session_id = NEW.session_id AND seq = NEW.seq;
    INSERT INTO message_search (rowid, text)
    SELECT k.row, t.text
    FROM message_texts t JOIN message_search_keys k USING (session_id, seq)
    WHERE t.session_id = NEW.session_id AND t.seq = NEW.seq;
END;

CREATE TRIGGER message_search_on_delete AFTER DELETE ON messages
BEGIN
    DELETE FROM message_search WHERE rowid =
        (SELECT row FROM message_search_keys WHERE session_id = OLD.session_id AND seq = OLD.seq);
    DELETE FROM message_search_keys WHERE session_id = OLD.session_id AND seq = OLD.seq;
END;

-- A reply is saved again each time a tool call in it is answered; its words rarely change.
CREATE TRIGGER message_search_on_update AFTER UPDATE OF body ON messages
WHEN OLD.body IS NOT NEW.body
BEGIN
    DELETE FROM message_search WHERE rowid =
        (SELECT row FROM message_search_keys WHERE session_id = OLD.session_id AND seq = OLD.seq);
    DELETE FROM message_search_keys WHERE session_id = OLD.session_id AND seq = OLD.seq;
    INSERT INTO message_search_keys (session_id, seq)
    SELECT session_id, seq FROM message_texts WHERE session_id = NEW.session_id AND seq = NEW.seq;
    INSERT INTO message_search (rowid, text)
    SELECT k.row, t.text
    FROM message_texts t JOIN message_search_keys k USING (session_id, seq)
    WHERE t.session_id = NEW.session_id AND t.seq = NEW.seq;
END;

-- What was said before this step.
INSERT INTO message_search_keys (session_id, seq) SELECT session_id, seq FROM message_texts;
INSERT INTO message_search (rowid, text)
SELECT k.row, t.text FROM message_texts t JOIN message_search_keys k USING (session_id, seq);
