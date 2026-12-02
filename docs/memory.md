# Agent memory

A new chat starts blank: the agent knows its brief and its skills, and nothing of what you told it
in other chats. Skills (see `docs/skills-from-runs.md`) carry a whole way of working; they are too
big for one fact ("posts on X stay under 280 characters", "my calendar is the work one"). This
feature lets what was said before reach the agent again.

Ideas taken from agent-beacon (`cli/beacon/internal/learning`, its `beacon-memory-recall` and
`beacon-memory-distill` skills, and `beacon handoff`): recall by two or three distinctive words, all
of them first, fewer when that finds nothing; old history shown as unchecked, apart from anything a
person approved; lessons with a kind, a "when it applies" line and the source they came from; a
newer lesson superseding an older one; a brief carried into a new session.

## Phases

1. **Recall** (built): a full-text index of every chat and a `recall` tool every agent has.
2. **Notes** (built): short notes per agent, or for every agent, proposed with a `remember` tool
   and kept only once you allow each one. They go in the agent's brief.
3. **Carry-over**: "Continue in a new chat" starts the new chat from the old one's summary
   (`Message::Summary`), linked to where it came from.

## Phase 1: recall

```mermaid
graph TD
    Save["put_message / rewind / delete chat"] -->|triggers| Index[("message_search (FTS5) + message_search_keys")]
    Call["recall {query, limit}"] --> Q["recall::queries: quoted prefix words, AND then OR"]
    Q --> Search["Store::search_messages: the agent's chats, not this one"]
    Index --> Search
    Search --> Told["recall::told: dated hits, who wrote them, marked unchecked"]
    Search -->|a hit from a channel chat| Outside["call.outside: taints the turn"]
```

- `db/migrations/037_message_search.sql`: the view `message_texts` (the words of your messages,
  the agent's replies and summaries; tool calls and their output are left out), the index, and
  triggers on `messages` that keep it up to date on insert, change and delete (rewinding a chat or
  deleting it takes its words out). Existing chats are indexed by the migration.
- `src/recall.rs`: the tool, its query building and what the model is told.
- `src/run.rs` `run_recall_calls`: answered at once, on the UI thread, like `skill`.
- Team members and helpers do not get it (`delegate::helps`): they see only their task.

## Decisions

**ADR-1: the database keeps the index, not the app.** Triggers on `messages` see every write,
including rewinds and the cascade when a chat or agent is deleted, so no code path can forget to
update it. Cost: every saved message is written twice. `messages` has no rowid, so a key table
maps each message to its index row.

**ADR-2: search words, not meaning.** FTS5 is built into SQLite and needs no model, download or
background job. Words are quoted (no query syntax gets through) and matched as prefixes, so
"invoice" finds "invoices"; accents are ignored. Embeddings can come later if word search misses too
much.

**ADR-3: a hit from a channel chat is outside text.** Someone other than you writes in those
chats, so what is recalled from them taints the turn like a web page does (`guard::taint`): what the
agent does next waits for your go-ahead. Hits from your own chats go through the injection check
like any other result.

**ADR-4: only the agent's own chats, never the open one.** Another agent's chats are not its
business, and the open chat is already in front of it.

## Phase 2: notes

```mermaid
graph TD
    Call["remember {title, when, body, for_all_agents, replaces}"] --> Hold["guard.review: notes::check holds it, rule memory.remember"]
    Hold -->|card here, and where approvals go| You["Allow / Refuse"]
    You -->|Allow| Save["run_remember_calls: parse, secret check, make, put_note"]
    Save --> Notes[("notes")]
    Notes --> Brief["brief_of: notes::brief after the agent's prompt"]
    Notes --> Page["agent page: Remembered, Forget"]
```

- `db/migrations/038_notes.sql`: `notes`, deleted with its agent; a shared note (`agent_id` null)
  stays.
- `src/notes.rs`: the tool, the hold and its card text, limits, the brief section.
- `src/store/notes.rs`, `App::notes` (loaded at start), `App::forget_note`.
- `src/ui/agent_form.rs` `notes_field`; demo scene `agent-notes`.

**ADR-5: every note waits for you.** The `remember` call is held like a call the guard questions.
The card shows the note word for word, and what you allow is exactly what gets saved. A note
reaches every later chat, so letting a model write one alone (or text it read, through it) would
be a lasting prompt injection. Unattended runs (schedules) time out and refuse, as for any hold.

**ADR-6: whole notes in the brief, no kinds, no history.** Notes are short (title 120, when 200,
body 1,000 characters) and at most 8,000 characters of them go in the brief, newest kept. Skills
needed descriptions and on-demand reads because they are long; notes are not. Beacon's kinds
(workflow, gotcha…) are dropped: nothing reads them. Replacing a note changes it in place; the
old words stay in the chat that replaced it.

**ADR-7: no secrets.** A note that looks like it holds a password, key or token is refused when
saved (`guard::secrets::find`). Personal details are allowed: "my calendar is the work one" is
the point.

## Settings

Settings → Memory has two switches, both on until turned off: **Recall earlier chats** (the
`recall` tool) and **Keep notes** (the `remember` tool and the saved notes in briefs; off keeps
them saved). `App::without_memory_off` takes the tools out; `brief_of` leaves the notes out.

## Not built

- Carry-over (phase 3).
- Searching chats from the sessions list (the index from phase 1 is ready for it).
- Notes for team members: they have no `remember` tool, but they do get their own and shared
  notes in their brief.
