# Workflow builder

Agents run saved flows with branches, loops and fixed steps, so a model does not work out the same
job from scratch each time. You build and edit a flow by hand on the Workflows screen.

Status: agreed 2026-11-13. **Phase 1 built** (branches, loops, `set`, expressions, the editor); **P2 done** (`try`, MCP tools, taint tracking, `flow`, `delegate`; `http` was left out and is not planned); **P3 started** (`code`, the editor's test run, and `wait` and `parallel` built). Extends `src/workflow/` (see `workflow/mod.rs`); read that
first.

## What exists today

A workflow is a list of steps, learned from a chat (`teach_workflow`), saved with its agent, run from
the Workflows page or by an agent's `run_workflow`. Three step kinds: `tool`, `generate` (model
writes text), `decide` (model picks one of fixed options). Five tools: `shell`, web, `read_file`,
`write_file`, `edit_file`. A step that fails ends the run. References are `{{inputs.x}}` and
`{{bound.path}}`. Nothing branches or repeats, and there is no editor.

## Requirements

Functional

- Branch (`if`, `switch`), repeat (`for_each`, `while`), run branches at once (`parallel`), recover
  (`try` with retry and a catch path).
- Helper steps: `set` (build or reshape values), `code` (a script), `http`, `wait` (delay or
  approval).
- Tool steps may call the five current tools, any MCP tool the agent has, another saved workflow of
  the same agent (`flow` step), or hand a task to an agent (`delegate`).
- A visual editor: a stack of cards, one form per step, indented child lists inside containers,
  add / move / delete, a picker for earlier outputs, live validation.
- Started by you or by an agent's `run_workflow`. Schedules already target workflows
  (`docs/scheduler.md`) and need nothing new.
- Old workflows, and drafts learned from a chat, keep working and open in the editor.

Non-functional

- **Deterministic.** A model runs only in `generate`, `decide` and `delegate` steps, and the editor
  marks them. Everything else is the same on every run.
- **Safe unattended.** The same guard gate as agents (`docs/guardrails.md`). A bad definition is
  caught at save time; a run can fail only on data.
- **Bounded.** Every loop, script and run has a cap, so a flow cannot spin forever or eat memory.
- **Stoppable.** Stop works at once, inside loops, scripts, parallel branches and waits.
- **Observable.** A run shows each step as it ran, nested the way the flow is, with iteration
  numbers.
- **Survives the app closing** where it waits for you (approval), and says so where it cannot
  (everything else keeps today's "the app was closed" failure).

Out of scope: channel or webhook triggers, several triggers in one flow, a free node canvas, flows
shared between agents, flow version history (there is one draft and one published copy, see
ADR-9).

## Architecture

```mermaid
graph TD
    Editor["Editor (ui/workflows.rs)"] -->|Definition JSON| Validate["validate()"]
    Teach["teach_workflow / draft"] --> Validate
    Validate --> Store[("workflows.definition (SQLite)")]
    Start["Run: page, run_workflow, schedule"] --> Engine["Engine (tree walker)"]
    Store --> Engine
    Engine --> Expr["Rhai: conditions, {{= expr}}, code"]
    Engine --> Env["Env: tool, model, cancel"]
    Env --> Guard["guard gate"]
    Guard --> Tools["shell, web, files, MCP, delegate"]
    Env --> Model["generate / decide"]
    Engine -->|"sub-flow (depth capped)"| Engine
    Engine --> Runs[("workflow_runs: nested step log, pause state")]
    Runs --> RunView["Run view"]
```

The engine stays a pure function of a `Definition` and an `Env`, as now, so it is tested without a
network or shell. Control flow lives in the engine; effects live behind `Env`.

### Definition

Same JSON, `Step` stays one struct with a `kind` string and optional fields (stored definitions
parse unchanged). New kinds and fields, all optional:

| kind | fields | meaning |
|---|---|---|
| `if` | `cond`, `then`, `else` | run one child list |
| `switch` | `on`, `cases: [{when, steps}]`, `default`, `all` | first matching case, or every matching case in order when `all` is true; `default` only if none match |
| `for_each` | `over`, `as`, `steps`, `on_error`, `collect` | binds a list of per-item results |
| `while` | `cond`, `steps`, `max`, `collect` | repeats while true, at most `max` times |
| `parallel` | `branches: [{name, steps}]`, `on_error` | binds a map name → result |
| `try` | `steps`, `retries`, `backoff_ms`, `catch` | catch sees `error` |
| `set` | `values` | map of name → expression, bound as one object |
| `code` | `script`, `input` | Rhai script, returns a value |
| `http` | `method`, `url`, `headers`, `body` | returns status, headers, body |
| `wait` | `seconds` or `approve: "text"` | delay, or pause until you answer |
| `flow` | `workflow`, `inputs` | run a saved workflow of the same agent |
| `delegate` | `agent`, `task` | an agent does the task; its reply is the result |

`collect` (loops only, optional) is an expression over the round's own values: the item, `index`, and
what the steps in the body bound at any depth, inside an `if`, `switch` or `try` too (empty where that list
did not run in the round; a step inside a `parallel` branch comes back as the `parallel` step's own result).
It says what each round gives; without it a round gives what its last step gave. A loop with a `collect`
also becomes the workflow's result if nothing runs after it.

In a `shell` step's `command`, each `{{…}}` is filled in as exactly its text, quoted for where it sits (bare, inside `"…"` or inside `'…'`), so a value with quotes, `$(…)` or backticks can never become shell syntax; a plain word goes in as it is.

`tool` steps gain MCP tools by name (`mcp__server__tool`). `bind` and `notes` work on every kind
(`notes` is for whoever reads the workflow; the engine never reads it).

An empty list is a value like any other: the next step runs, a `for_each` over it runs no rounds and
binds `[]`, and nothing is invented to fill it. A container
sees everything bound before it plus, inside its body, `item`/`index` (for_each) or `error` (catch).
A name bound inside a body is visible only there; the container's own `bind` is what escapes.

### Expressions

One engine, Rhai, in three places:

- Condition fields (`cond`, `on`, `over`, `when`, `set` values) are Rhai expressions over the scope.
- Text fields keep `{{path}}` (path lookup, as now). `{{= expr }}` evaluates Rhai and inserts the
  result. No ambiguity with paths.
- `code` runs a script and returns a value.

Scope = `inputs`, each bound result by name, `item`/`index`/`error` where they exist, as Rhai
values converted from JSON. Rhai has no file, network or process access by default, and none is
added. Caps: operations, call depth, expression depth, string, array and map size, and a wall-clock
check through the progress callback, which also reads the stop flag. Expressions and scripts are
compiled at save time, so a syntax error is shown in the editor, not at run time.

### Run record

`StepLog` gains `path` (index trail, e.g. `2.then.0`) and `iteration`, both defaulted so old
records read unchanged. The log is flat and ordered; the run view indents by `path`. For long
loops, only the first and last iterations keep their full output, the rest keep status and a clipped
line (the 4000-character `KEEP` stays per step).

### Pausing (phase 3)

`wait` with approval saves the run's scope and cursor (`path`) and sets status `waiting`. The run
leaves its thread. It resumes when you answer on the Workflows screen, or after a restart, from the
saved cursor. Needs a migration: `workflow_runs.status` gains `waiting` (SQLite rebuilds the table to
change a CHECK), plus `state` and `waiting_for` columns. A timed `wait` under a few minutes just
sleeps on the run thread and fails on restart like any run; longer ones use the same save.

### Limits (defaults, all in one place)

| Limit | Value |
|---|---|
| Steps in a definition, nested counted | 50 |
| Nesting depth | 5 |
| `while` / `for_each` iterations | default 100, hard 1000 |
| Step executions in one run | 10 000 |
| `parallel` branches | 8 |
| Sub-flow depth | 5, and a flow may not reach itself |
| Rhai operations / one script's time | 1 000 000 / 10 s |

## Decisions

### ADR-1: Extend the existing definition

Status: accepted. Context: linear workflows are stored, taught from chat and run today. Decision:
add step kinds and optional fields to `Definition`; no new format. Alternatives: a graph format
with a migration (clean, but rewrites storage, teach and the engine at once); a separate feature
(two workflow concepts to explain). Consequences: old data needs no migration; `Step` grows many
optional fields (the cost of staying one struct); an older build rejects a new kind at validate.

### ADR-2: Nested tree, not a node graph

Status: accepted. Decision: containers own child step lists. Alternatives: free node graph. A tree
cannot loop back or fan in arbitrarily, which is the point: it always ends, joins are implicit, and
validation is a walk. The editor is a card stack, not a canvas. Consequences: patterns that need
`goto` are written with `while`. A graph view can render a tree later.

### ADR-3: Rhai for expressions and code

Status: accepted. Alternatives: a JS engine (QuickJS, Boa): familiar, heavy, harder to cap; a small
home-made condition DSL: too weak for the "full expression engine" asked for. Decision: Rhai, pure
Rust, no new native dependency (this app already fights for one SQLite), with limits set per
engine. One syntax for conditions, templates and the code node. Consequences: users learn Rhai
(small, JS-like); `{{path}}` remains the common easy case; scripts cannot do I/O, which is by
design, since I/O is a step the guard sees.

### ADR-4: The guard gate applies to every tool-like step

Status: accepted. Decision: `tool`, `http`, `delegate` and `flow` (its inner steps) go through the
same unattended gate and secret checks as agent calls. Values from web, MCP and `http` keep their
taint through `bind`, `set`, `code` and loops: a value derived from a tainted one is tainted, and a
tainted value reaching a gated action is handled as in a chat. `code` and `set` cannot launder
taint. Consequences: taint is tracked per bound result, not per field, which over-taints; that
errs on the safe side. Needs checking against `guard/taint.rs` when built.

### ADR-5: Results collect into lists and maps

Status: accepted. Decision: `for_each` binds an array of per-iteration results, `parallel` a map of
branch name → result. `on_error: stop` (default) ends the run at the first failure; `continue`
records the failure and puts `null` at that item or branch. Alternatives: side effects only
(forces `set` boilerplate). Consequences: a long loop's results live in memory for the run; the
caps above bound it.

### ADR-6: Waiting persists, everything else does not

Status: accepted. Decision: only `wait` with approval (and longer delays) is resumable. Other runs
keep today's "interrupted" failure on restart. Alternatives: persist every step (checkpointing
cost, replay of non-idempotent tools); live only (an approval would not survive a restart, which
defeats it). Consequences: a step in progress when the app closes is never replayed; a resumed run
continues after the `wait`, so the waiting step is the only checkpoint.

### ADR-7: Sub-flows and delegation stay inside the agent

Status: accepted, amended by ADR-12. Decision: `flow` runs only a workflow the running agent may
run; `delegate` uses the existing delegation. Recursion is rejected at save (static call chain) and
capped at run time. Consequences: `delegate` is the one non-deterministic tool step and is marked as
such.

## Risks

| Risk | Mitigation |
|---|---|
| Runaway loop or script | Hard caps, progress-callback timeout, stop flag checked per step and per script operation block |
| Taint laundered through `set` / `code` | ADR-4; tested with a tainted web result reaching a gated shell step through each helper |
| Run view unreadable for big loops | Keep first/last iteration in full, fold the rest |
| Editor complexity | Cards and forms only; reuse existing form components; ship create/edit/validate before anything else |
| Resume after restart runs a stale scope | State saved at the `wait`; resume re-validates the definition and fails clearly if it changed |
| Rhai dependency surprises | Pin the version; engine behind one module so it can be swapped |
| Taught drafts stay linear | Accepted; `teach_workflow` is not asked to write control flow. Edit in the editor |

## As built in P1

- `while` runs its body first, then repeats while the condition holds, so the condition can read what
  the body bound (nothing else changes between rounds). A loop still true after `max` rounds fails
  the run rather than stopping quietly.
- `index` counts from 0; the run log's round numbers count from 1.
- `generate` with `reply: [{name, kind}]` (kinds `text`, `number`, `yes_no`, `list`) asks the model for a JSON object of those fields and gives back that object, so later steps can use `result.field` in conditions, switches and loops. A number written as text, "yes" for true and a single value for a list are taken as meant; any other mismatch sends the reply back to the model, with what was wrong, up to 2 more times, then fails the step. `decide` re-asks the same way when the answer is not one of its options.
- **Discover fields.** After a top-level step has been tried, its card offers a model picker (the workflow's agent's model unless one is chosen) and a Discover fields button. The model is shown the step's real result (cut to 6000 characters, through the guard like any step's model call) and names its top-level fields; only names the result really has are kept, and their kinds come from the real values. They are kept on the step as `found` (never run by the engine) and offered by name in Use a result, as `result.field`. A result that is text, a list or a single value has no fields to find.
- `switch` compares by equality only (a whole number equals the same number written with a point). To test a different condition in each case, switch on `true` and write a condition in each `when`; with `all` set every case that holds runs, as with n8n's "send data to all matching outputs".
- The editor's condition operators are is, is not, contains, does not contain, starts with, ends with, matches the pattern, is empty, is not empty, is more than, is at least, is less than, is at most. "Matches the pattern" is a regular expression (`text.matches("^a+")` in an expression), bounded in size.
- A `set` step's values each see what was there before it, not one another.
- The editor checks on adding, removing or moving a step, on Save, and on its Check button, not on
  every keystroke. Tool arguments are one JSON box. A chat draft is saved first, then edited.
- A step run more than five rounds keeps 200 characters of output instead of 4000.

## As built in P2

- `try`: `steps` is what is tried, `retries` (0 to 10) runs them again after a failure, `backoff_ms`
  (up to 60 000) waits between attempts and ends at once on Stop, `catch` runs when the last attempt
  fails and sees `error` (the failure's text). The `try`'s own `bind` is the body's last value, or
  the catch's. A stop is never caught. What the body or catch binds stays inside, as in other
  containers. Without a `catch`, the run ends at the step that failed, as without a `try`.
- MCP tools: a `tool` step may name any tool of an MCP server that is on (`mcp__server__tool`, as
  the MCP page and chats show it). A tool that is gone or whose server is off is said before the
  run starts. Sign-in tokens a call renews are saved when the run ends. A result is the server's
  text.
- Taint (ADR-4), as built: tracked by name for the whole run and never cleared. A tool result is
  outside text when `guard::taint::result_source` says so (web, MCP, and, in a folder that is not
  trusted, files and commands). A step's result is outside text if it is, or if the step reads a
  name that is. That covers `{{name}}` and every name in an expression, so `generate`, `set`,
  loops and `try`'s `error` carry it on and cannot launder it. A tool step that acts, and reads
  such a name or sits in a branch or loop chosen by one, is passed to the guard as acting after
  outside text: you are asked on a card, or the step is refused when nobody can be asked (a
  schedule). So a flow that fetches a page and then writes a file from it now asks first, where
  before it did not. Over-holding is possible (a name used in two places stays held, and words
  inside quotes in an expression count); under-holding is not known.
- `flow`: `workflow` is the name (any case) of another workflow of the same agent, `inputs` an
  object of values (text in them may use `{{...}}`), `bind` is required and holds the other
  workflow's last value. It runs inside the same run: same step count (10 000), same Stop, its steps
  shown nested under the card (`2.flow.0`). It sees only what it is given as `inputs`. A workflow
  may not run itself, even through others, and may be nested 5 deep. Saving refuses a missing or
  circular one, and a run checks before it starts (including the tools and MCP servers the other
  workflows use). Renaming or deleting a workflow another one runs is found when that one next
  runs or is saved, not at the moment. Outside text: the other workflow is held only if what it
  was given is outside text; what it fetches itself comes back as outside text as usual.
- `delegate` is a `tool` step with the tool `delegate` and arguments `agent` (an agent by name,
  fixed text, any case: one of the workflow's own team first, else any agent in the roster),
  `task` (text; `{{...}}` allowed) and `background` (yes: start it and go on). The editor shows it
  as the **AI Agent** step. An agent the workflow names is made ready before the run starts
  (so one that does not exist, or has no model, is said up front). It takes the task as
  in a chat: fresh, with its own brief, model, tools and folder, unattended, up to 20 model calls.
  Stop ends it. The answer is the step's result, as text. Each task is filed as a run of the
  member's own under the Runs page. It goes through the guard like any acting step: if its task
  reads outside text, you are asked first, and the member then works with that outside text in
  view, so what it does is held too. Its answer counts as outside text if it wrote it with outside
  text in view. Cards it raises go where the workflow's do. A model writes the answer, so the
  step is not deterministic; the editor shows it as a tool step, with its agent and task.
## As built in P3

- `code`: `script` is a Rhai script over what is in scope (the same names as an expression sees).
  Statements, loops and functions are allowed; its last value is the result, bound as usual. Same
  sandbox and caps as expressions (1 000 000 operations, 10 s, Stop ends it); no files, network or
  programs. Saving compiles it and names the first problem; an undefined name is caught there.
  What it reads counts as the step's inputs for taint, so it cannot launder outside text. There is
  no `input` field: the script reads the values it needs by name.
- Test run: at the foot of the editor, with one box of `name = value` lines for the inputs (missing
  ones take their defaults). It runs the workflow as it stands in the editor, saved or not, after
  the same check as Save, and shows each step nested, as the run page does. It runs for real: the
  steps use the tools, MCP servers and team members, and the guard asks for a go-ahead on a card in
  the editor as it would anywhere. Nothing is saved, not the workflow and not the run; its model
  calls are counted in usage. Stop works; closing or saving the editor stops it and forgets it.
- `wait`: `seconds` (1 to 604 800, a week) or `approve` (text, `{{...}}` allowed), not both. Up to
  120 seconds is waited out where the run is, and Stop ends it. A longer delay, or any approval,
  pauses the run: it unwinds, each level leaving a frame (`workflow/pause.rs`: which step of which
  list, the loop's items and round and results so far, the `try`'s attempt, the branch taken, the
  `flow` it was in, and what was bound there), and the frames with the step log, usage and the names
  held as outside text make a snapshot. Resuming walks the frames back down, so steps before the wait
  never run again and the log keeps one line per step. Approved (or the delay over), the wait's
  value is `{approved: true}` or `{waited: n}`; declined, the step fails with "You declined this
  step.", which a `try` around it can catch. A wait inside a catch, loop, branch or another workflow
  works the same.
- Where a pause is kept: not in the run's status. SQLite cannot change a `CHECK` without rebuilding
  the table, and rebuilding `workflow_runs` would clear the links schedules keep to it. So a paused
  run stays `running` and has a row in `workflow_waits` (migration 023): the snapshot, what it
  asks, when a delay ends, and the steps it was running, so editing the workflow meanwhile does not
  change it. Start-up does not mark such a run as cut off, and the 30-day clean-up keeps it. Workflows
  it runs through `flow` are looked up as they are now; if one changed so that the saved position no
  longer fits, the run fails saying the workflow was changed.
- Answering: on the Workflows page a waiting run shows what it asks with Approve, Decline and Stop
  it (Go on now, for a delay). The half-minute tick goes on by itself with delays that are over.
  A run an agent or a schedule started tells them it paused and that what it makes later does not
  come back to them. A wait in the editor's test run stops the test there and says so. Model calls
  are counted for each stretch of a run, so a resumed run is not counted twice.
- `parallel`: `branches` is a list of up to 8, each a `name` (letters, digits, underscore, unique) and
  steps; `on_error` is `stop` (default) or `continue`. The branches run at once on their own threads
  and the step ends when all have. Its result is an object of branch name to that branch's last value
  (`null` for a branch that failed under `continue`, or that was stopped). Each branch starts from
  what is bound before the step, binds inside itself only, and cannot see its siblings. Under `stop`,
  the first failure ends the others before they start another step (a tool already running is not
  interrupted) and the run fails at that step. Stop ends all of them. The log lists the `parallel`
  line and then each branch's steps in the order the branches are written, with the branch's name in
  their path (`0.news.0`), so lines do not interleave by timing. Step counts, model use and held
  names from all branches are added to the run's. Outside text from any branch holds the whole
  result object, so a step reading even a clean branch's result is held. A wait that would pause the
  run (an approval, or more than 120 seconds) cannot be inside a branch: saving refuses it, and a
  workflow run through `flow` that does so fails at run time, since a pause needs one position to
  save. Short waits are fine. The engine's tools, model and workflow lookup now have to be safe to
  share between threads.

## Phases

**P1 — branching, loops, editor (built).** Rhai module and limits; `if`, `switch`, `set`, `for_each`,
`while`; `{{= expr}}`; nested validation; nested step log and run view; the editor (create, edit,
validate, delete, open a taught draft). No new tools.

**P2 — recovery and reach (built, except `http`, which was left out: a tool step can already fetch pages, and an MCP server covers other APIs).** `try` with retry and catch; `http`; MCP tools in `tool` steps;
`flow`; `delegate`.

**P3 — concurrency and humans (built).** `parallel`; `code`; `wait` with approval and persisted runs
(migration, pending list, resume); test-run from the editor with inputs and per-step output.

Each phase ships alone and leaves workflows that ran before running the same.

## Graph view

Status: designed 2026-11-14. **G1, G2 and G3 built.** A second view of the same editor state, for people who think
in boxes and wires. The card editor stays: it is the keyboard and screen-reader route, and the place
every box of a step is typed.

### What it is for, and what it is remembered by

One job: read a flow at a glance and rearrange it by hand without it turning into spaghetti. It is
not n8n's free graph (ADR-2 stands: a tree, so it always ends and a join is implicit). What makes it
ours, in order:

1. **Containers are frames.** `if`, `switch`, `for_each`, `while`, `try`, `parallel` and `flow` draw
   as a labelled frame holding their steps, so nesting is seen and not followed along wires.
2. **A model step looks different.** `generate`, `decide` and `delegate` have a dashed outline and a
   model glyph; everything else is solid. The deterministic/model line is the design's main promise,
   and it is drawn in shape, not only colour.
3. **A run paints onto the graph.** The step log is keyed by the same paths the graph uses, so a test
   run or a real run shows each node waiting, running, done or failed, with its output one click
   away, and a paused run shows where it waits.

### Layout (pure, in `workflow/layout.rs`, tested without a screen)

Steps flow top to bottom down one spine. A branching step puts its lists side by side as columns
(`then`/`else`, each `switch` case and `default`, each `parallel` branch), each column a spine of its
own, labelled on its first wire. A loop frame carries a return-arc glyph on its left edge, not a
wire. Wires are drawn between neighbours only, vertical, with a quad curve into a column; they are
never drawn by the person, so a loop back is not possible, and a join below a frame is implied by the
frame's end. Node 240 wide and 56 tall; 32 between steps; frame padding 16 and a 28 header; 24
between columns. A wide `switch` or `parallel` scrolls sideways; pan covers it.

### Interaction

- Select by click; the selected node's card form opens in an inspector on the right (the same form
  the card editor draws), so typing never happens on the canvas.
- Move by drag (once the pointer has gone about 3 pt a translucent copy follows it). Wires show an
  insertion line and a dot where it would land; frames that can take the step light up; the pointer
  says not allowed over the step's own frame. Dropping in the same view moves, Option copies. A drop
  that cannot land animates back. Every drag is undoable.
- Add: a `+` on each wire and on an empty frame, and the Add step button, open one searchable list of
  kinds, anchored where the step will go; its entries can also be dragged onto the canvas. There is
  no permanent palette column, so the canvas keeps its width.
- Keyboard, with no pointer: Tab enters the canvas; arrows move focus along the tree (up and down
  among siblings, right into a frame, left out); Enter opens the inspector; Option-up and Option-down
  move the step; `/` adds after the focused step; Delete removes. Ctrl-Z and Shift-Ctrl-Z undo and
  redo, with no limit on depth, naming what they reverse. A context menu on a node or wire repeats
  Add, Duplicate, Move up, Move down and Delete.
- Pan by dragging the background or the wheel; zoom with Ctrl-wheel or pinch, 70% to 140%. Below 85%
  a node drops its second line instead of shrinking text under 10 pt.
- Motion: the drag copy, a 120 ms settle on drop, and nothing else. With reduced motion it settles at
  once.

### Look (uses the kit's tokens, so light and dark both follow the desktop)

| Part | Token |
|---|---|
| Node fill, frame fill | `layer_01`, `layer_02` inside a frame |
| Node title, subtitle | `ui_medium` in `text_base`, `small` in `text_muted` (kit-tested at least 4.5:1; `text_faint` is only 3:1, so never for a node's own words) |
| Wire | 1.5 pt `border_strong`; 2 pt `bg_accent` when it touches the selection |
| Selected node | `layer_03` fill and a 2 pt `bg_accent` border |
| Keyboard focus | a separate 2 pt ring offset 2 pt, so focus and selection are not confused |
| Model step | dashed `border_strong` and a glyph |
| Problem | a warning glyph and the first problem as text under the title (`warning.icon` colour is not alone) |
| Run state | glyph and word: waiting, running, done, failed |
| Port, wire hit area | 8 pt drawn, 24 pt hit |

Controls are at least 28 by 28 pt, as on desktop. Each node reads to a screen reader as "Step 3 of 5:
For each name in files, holds 2 steps, problem: …"; wires are decorative.

### ADR-8: Draw the tree, own the layout

Status: accepted (design). Context: the ask was an n8n-style builder. Decision: draw the existing
tree as frames and spines, laid out by our own pure function, in Rune's canvas for wires and plain
elements for nodes; edit through the editor model's existing add, move and remove. Alternatives:
(a) a free node graph with new storage, engine and migration, rejected under ADR-2; (b) the kit's
mermaid renderer, which is static, has no hit testing and cannot nest live editing; (c) a graph view
only, rejected because a canvas alone is not reachable by keyboard or screen reader. Consequences: a
layout function and undo stack to write and test; wires cannot be drawn by hand; patterns that would
need a goto stay `while`.

### Phases

**G1 — see it.** `layout.rs` with tests; the graph view (nodes, frames, wires, pan, zoom); a
Cards/Graph switch; click to select with the inspector; keyboard focus and arrows. No editing on the
canvas yet beyond what the inspector does.

**G2 — move it.** Move, copy and insert by drag; the Add step list and `+` on wires; undo and redo;
context menu; Option-arrows and Delete.

**G3 — watch it.** Run state on nodes from the step log, live during a test run; problems shown on the
nodes; a paused run's wait highlighted with Approve and Decline on the node.

Left out on purpose: a minimap, colour per kind of step, a permanent palette column, drawn wires.

### As built in G1

- `workflow/layout.rs` is the pure layout and the arrow-key walk, with tests (no overlaps, every step
  inside its frame, the same steps always drawn the same, navigation across frames and columns).
  `flow_graph.rs` holds the view state and camera; `ui/workflow_graph.rs` draws it.
- The camera is Rune's own: two `Live` values under the drawing, so a wheel scroll or pinch moves it
  without the view running again. Middle-button and Space-drag panning, which Rune's canvas example
  has, are not wired yet; the wheel and pinch (Ctrl-wheel) are.
- A **Cards / Graph** switch sits by the title. It opens on Cards for now: in G1 the graph cannot add
  or move steps, so Cards stays the working view. G2 flips the default to Graph.
- Graph mode uses the whole window: the drawing, and a form column on the right. With a step selected
  the column is that step's own form (the card editor's, without the steps inside it, which are boxes
  on the canvas); with nothing selected it is the workflow's own: name, goal, agent, inputs, done-when,
  problems and test run. A switch's cases and a `parallel` step's branches are edited there too.
- Wires are drawn over the frames and under the steps. A step's way out of a frame goes straight down
  to a join line under the tallest column and then in to the middle, so a short column's wire never
  crosses the one beside it.
- Fit makes the drawing as big as fits the view, from full size down to 70%, centred if it fits and
  from its left edge if not; it runs by itself once, when the view first says how big it is, and on
  the Fit button. Below 85% a node drops its second line.
- One focus stop, not one per node: the canvas takes Tab once, and the arrows move the selection,
  which is the cursor (Escape clears it). This replaces the design's separate focus ring and
  selection on each node, which would have put every step in the Tab order. The canvas gets the ring.
- Not yet: dragging, the Add step list and `+` on wires, undo, the context menu, run state on nodes
  (all G2 and G3), and the 2 pt wire highlight beyond the selected step's own wires.

### As built in G2

- **Drag.** Press a step or frame and move more than 3 pt: it is dimmed where it was, a translucent
  copy follows the pointer by the spot it was held at, a 3 pt accent line shows the place between steps
  where it would land (an empty list's slot is outlined instead), and the frame that would hold it is
  outlined. Where it would stay, or outside every list, nothing is drawn and the drop does nothing.
  Release moves it; Option held at release leaves a copy (with new ids, and its results kept under
  `name_2`, `name_3`… so none is taken twice; a reference inside the copy to a name that was renamed
  shows as a problem to fix). Escape during a drag cancels. A step cannot be dropped inside itself:
  the lists inside it are not offered, so over its own columns it lands in the list around it.
  Dragging the background pans, as the wheel does. All of this is in `Layout::drop_target`, tested
  without a pointer.
- **Add.** The Add step button in the header opens the list of kinds and adds after the selected step
  (or at the end of the top list). A `+` also shows on the wires either side of the selected step, and
  an empty list's slot is itself the button. The `+` is not on every wire at once, so the drawing is not
  covered in buttons; and there is none before the first step of a frame, where the column's name is
  (drag a step there, or select the step and use Add step). The list is not searchable: with 13 kinds
  it is short.
- **Keys** (on the canvas): Delete or Backspace removes the step; Alt and an arrow moves it among its
  list; Ctrl-D copies it after itself; Ctrl-Z and Shift-Ctrl-Z (or Ctrl-Y) undo and redo; `/` opens
  the Add step list. A right-click on a step selects it and opens a menu: Duplicate, Move up, Move
  down, Delete, with the same shortcuts shown.
- **Undo** covers changes to the structure of the steps: add, delete, move, copy, a case or branch added
  or removed. It is a stack of the steps as they were, 200 deep, named ("Undo move step" on the button's
  hint), and a change after an undo ends the redo. Typing in a box is not on it (the box has its own
  undo), so undoing a change also takes back what was typed into the steps since it. Undo and Redo
  buttons sit in the header in both views.
- The form beside the graph is narrow, so the Id and result-name boxes sit under the step's name and its
  move and remove buttons instead of beside them.
- Still to do: run state on nodes and problems on nodes (G3); a search box in the Add step list; the
  graph as the default view, which waits for G3 so the first thing shown is the one that shows a run.

### As built in G3

- **A run on the steps.** The log's paths are turned into editor positions by `workflow/trace.rs`
  (`loc_of`: `then`, `else`, `body`, `caseN`, `default`, `catch` and a `parallel` branch's name; the
  steps of another workflow run by a `flow` step are not drawn here, only the `flow` step itself).
  Each step shows the worst of its rounds, as a glyph and a word, never colour alone: a check (with
  `×3` for three rounds), a circled X and "failed", "running", "waiting". A failed or running step's
  edge is drawn in the warning or accent colour as well, a frame's mark is in its title bar, and the
  step's hint says why it failed.
- **Live.** The engine tells an optional watcher the whole log each time a step begins or ends (a
  `running` flag on each line, never written to a saved log), so a test run paints as it goes: the
  run's worker passes it to the screen. A very long run tells it less often, and a branch of a
  `parallel` step says nothing until it is joined.
- **Which run.** The test run if there is one, else the workflow's last run when "Show last run" is on
  (only for the workflow the page has open). A banner above the drawing says which, how many of the
  steps it reached and how many failed, with Hide run.
- **Approve and Decline.** A paused last run shows what it asks in the banner, with Approve, Decline
  and Stop it (Go on now for a delay), rather than on the step's own box, where there is no room; the
  step itself is marked "waiting". A test run that reaches a wait stops there and says so.
- **One step's rounds.** Select a step and the form beside the drawing is followed by what the run did
  there, round by round, with time, output or error.
- **Problems.** A step with a problem shows `!` at the right of its box and the problem as its second
  line (and in its hint when the drawing is small enough to drop that line). Problems are matched to
  steps by the id they name, so a problem that names none (a missing name, an input) stays in the
  workflow's own form. They are as fresh as the last check: structural edits, Save and Check.
- **Graph is now the view the editor opens on**, as the plan said once it could show a run; Cards is
  one press away and keeps working.

## Examples and a trap in the expression language

- **Examples.** Seven small workflows (`workflow/examples.rs`, tests only now; the Add examples
  button is gone) between them use every kind of step but `while` and `delegate`. They run only
  `echo`, `ls`, `sleep` and `date` and change nothing; the tests run them through the app.
- **`trimmed()`.** Rhai's own `trim()` cuts the string it is called on and gives back nothing, so
  `out.stdout.trim()` is empty and `out.stdout.trim().split("\n")` fails. Expressions, `{{= … }}` and
  scripts have `trimmed()` instead, which gives the trimmed text and leaves the value alone
  (`files.stdout.trimmed().split("\n")`). The same holds for any Rhai method that edits in place.


## Simpler to use (S1)

The first version asked for expert knowledge: ids, result names, `{{x.stdout}}`, expressions. The
editor now hides that behind plain words, and the expert forms are one press away.

- **Add step** lists six steps under *Common* (Use a tool, Ask the AI, Check something, Repeat for
  each, Pause or ask me, Do at once) and the rest under *More* (`KINDS` in `workflow/editor.rs`, each
  with a group and a one-line hint). Labels are short because the list is narrow; the hints are the
  entries' accessible descriptions only, as the kit's `Select` does not draw them.
- **Id and "Keep the result as" are under Advanced** (`App.wf_advanced`, one switch for the editor).
  A step is given a result name the first time something uses it, so nobody has to invent one.
- **Use a result** (was "Insert a name") lists what a box can reach in words: *Input: folder*,
  *Output of: shell: `ls`*, *Exit code of: …*, *The current item*. `Editor::scope` is the one walk of
  what a box can see; `names` (for checking) and `results` (for the list) both read it. `resolve`
  gives a step its name when its result is first used.
- **A tool's arguments are a form, not JSON.** The boxes come from the tool's own schema
  (`params_of` in `workflow/editor.rs`; built-in tools, MCP tools, and `delegate` with the agent's
  team as the choices): "Command", "Path", "Url". What the tool needs shows first; the rest show
  when filled in or under Advanced. Whole numbers and numbers are saved as numbers, yes/no is a
  switch, a list of choices is a list, and a list or object is a JSON box. A number that holds a
  `{{reference}}` is saved as text and worked out when the step runs. Each argument keeps the kind
  it was opened as (`Param { edit, kind }`), so no schema is needed to save a step; an argument the
  tool does not list is shown as it is, not lost. Changing a step's tool clears its arguments.
- **The tool itself is chosen from the agent form's searchable list** (`ui/multi_picker.rs` with
  `single: true`: it shows the chosen tool's name, and choosing closes the list). One list state is
  shared by all steps (`App.wf_tool_picker`); `wf_tool_step` says which step opened it.
- **Conditions of `if` and `while` read "[result] [is / contains / …] [value]"** (`workflow/cond.rs`).
  The saved form is still an expression, `x.trimmed() == "pdf"`; one that is not of that shape opens
  as an expression, with no way to turn it into parts. `trimmed()` now accepts any value and only
  trims text, because the builder puts it on every left side (a command's output ends in a new line).

- **The graph says what a step does in a sentence** (`plain()` in `workflow/definition.rs`): "Run ls
  ‹folder›", "If files output contains "pdf"", "Repeat for each name", "Ask me first: Send the
  summary?". `{{inputs.x}}` reads as ‹x›, `.stdout` as "output". The second line of a box is the kind of
  step, not its id. `describe()` keeps its older, more literal wording for run logs and the chat.

Not done yet: the `switch` and `for each` boxes are still typed
expressions, and a new workflow still starts blank.

## Triggers and publishing (ADR-9)

A workflow has a **draft** (what the editor changes and a test run uses) and a **published** copy
(what runs for real). Publishing copies the draft over the published copy.

- **Trigger** is a field of the definition, not a step: `Manual` (the default) or
  `Schedule { timing, inputs }`, with the same timings as the Schedules page (`once`, `every`,
  daily/weekly, cron). The engine never reads it. In the graph it is the node at the top, and
  pressing it opens its form.
- **Published runs everything live**: an agent's `run_workflow`, the page's Run button, a `flow`
  step calling it, a schedule. A workflow that was never published, or was unpublished, answers
  "not published". The editor's **Execute workflow** (test run) always runs the draft.
- **Publishing a schedule trigger** writes one row in `schedules` (`from_trigger = 1`). Publishing
  again updates that row, so its fires stay with it; a manual trigger, or unpublishing, removes it.
  The Schedules page shows it, lets you pause it and run it now, and sends you to the workflow to
  change it.
- **Checks before going live**: the steps validate, every workflow it calls is itself published
  with no cycle, a schedule's inputs bind (a required input has a value) and its timing still has a
  next time. Nothing changes if one fails.
- **Where each starts**: workflows that existed before, ones saved from a chat and the examples
  start published. One made in the editor starts as a draft.
- **Revert** puts the published copy back as the draft; **Unpublish** takes it down and keeps the
  draft.
- **Left out on purpose**: version history, a webhook or channel trigger, running the draft of a
  workflow that another workflow calls (a call always runs the callee's published copy, so saving a
  draft that calls an unpublished one is refused).

## Ask an agent (ADR-10)

The `delegate` step is no longer limited to the workflow's own team, and has its own entry in the
Add step list.

- **Any agent**: the step names an agent of the roster (its own team members win a name clash). The
  agent starts fresh and unattended, with its own brief, model, tools and folder, through the same
  guard, and its run is filed on the Runs page. This widens ADR-7, which kept delegation inside
  the agent: the agent a flow calls may have tools the flow's own agent does not, so what it may
  do is decided by its own settings and the guard, not by the workflow.
- **Wait or not**: by default the step waits and its result is the agent's answer. With
  **Background** on, it starts the agent on a worker and the flow goes on at once; the step's result
  is only a note that it was handed over, so no later step can use an answer. Stopping the flow does
  not stop a background agent, and its run is filed when it ends (an app that closes first loses it).
- **Stored as** the existing `delegate` tool step, so the engine, the guard and saved workflows are
  unchanged; "AI Agent" is how the editor names it.

## Workflows on more than one agent (ADR-11, superseded by ADR-12)

An agent's settings (More options → **Workflows**) list the workflows it may run, so several agents
know and run the same flow. A team member its lead hands a task to is told its workflows and given
`run_workflow`; the run starts on the UI thread, asks in the lead's chat, and the member waits for
its result. Stopping the task stops the run.

## A workflow belongs to no agent (ADR-12)

Status: accepted. Decision: a workflow has no owner. The agents that may run it are the ones whose
`agents.workflows` lists it, and that one list is what both the agent's Workflows field and the
editor's **Agents** picker change. A new workflow starts with none.

- **Migration 036** lists each workflow on its old owner, gives a clashing name a number
  ("Daily 2"), copies `workflows` without `agent_id` (foreign keys off for that step, or the drop
  would delete runs and schedules), and records on each run the agent that ran it
  (`workflow_runs.agent_id`, `NULL` once that agent is deleted).
- **Names are unique** across the app, any case; the editor says so and a draft with a clashing
  name is not kept until it changes.
- **Running**: with no agent, Execute is off and a run says to choose one. With two or more, the
  editor shows **Runs as**, remembered for the next workflow opened. The Workflows page runs as
  that agent, or the first that may. `launch_flow` refuses an agent that no longer lists it, so a
  schedule whose agent was taken off fails with that said.
- **Schedules** keep their own agent. A trigger's schedule keeps the agent it had while that agent
  still may run it, else takes the one picked to run it.
- **`flow` steps** look among the running agent's workflows; saving checks among all of them, or the
  picked agent's.
- **`/save-workflow`** lists the saved workflow on the agent whose chat it came from.
- **Deleting an agent** only takes it off; its workflows stay.

## Taken from n8n (N1)

From `docs/n8n-comparison.md`, the small and safe part:

- **A step's own failure policy.** `tool`, `generate`, `decide` and `code` steps take `retries`
  (0 to 10), `backoff_ms` (at most 60 000) and `on_error: continue`, the same limits as `try`.
  `retries` runs the step again after a failure (never after Stop), and the step keeps one line in the
  log; one that still fails says `(tried N times)`. `on_error: continue` records the error on the step's
  line and binds `null`, and the run goes on. A loop's or `parallel` step's `on_error` is unchanged:
  it is about its rounds or branches, never the loop's own failure. `try` stays the block form for
  several steps with one way to recover. In the editor these are under **Advanced**.
- **Notes** on every step, shown under **Advanced** or when a step has one.
- **Secrets are kept as placeholders** in what a run record keeps: its inputs, output, error, and each
  step's line, output and error (`RunRecord::redacted`, at the store). A waiting run's snapshot keeps
  the real values, because it needs them to go on.
- **The compile prompt's tool list** comes from `STEP_TOOLS`, so it offers `web_fetch` like the check
  does.
- **The editor's own problems** (a box that is not a whole number, a line without `=`) name the step's
  id like `validate`'s do, so the graph shows them on the step.

Not taken: a root `on_failure` list. A `try` around every step does the same and the editor already
builds one; a second top-level list would touch every walk over the steps and the editor's places.

## Taken from n8n (N2)

- **What a box gives.** While a box that takes names has the cursor, a line under it shows what it
  gives with the inputs and results of the last **Run what comes before** (`App::preview`): an
  expression's value, or the text with its `{{…}}` filled in, or why it cannot be worked out yet.
  Nothing shows before anything was tried. Names were already finished as they are typed.
- **Tool search by words.** The picker's search (`picker::matching`, shared by every picker) also
  finds an item when each word typed starts a word of its label, name, description or group, in
  any order: "github issues" finds `mcp__github__search_issues`. These rank after the plain matches.
- **Copy and paste a workflow.** **Copy** on a card puts it on the clipboard as JSON
  (`workflow::export`: `oido_workflow`, `name`, `goal`, `definition`); **Paste workflow** on the
  Workflows page opens it in the editor as a new workflow, kept once it is changed
  (`workflow::import`). Pasted text is checked with `validate`, its trigger becomes manual (a
  schedule never comes in with someone else's text), and a name in use gets a number.

Not taken: a gallery of preset workflows. The Add examples button was taken out on purpose
(ADR-12 work); presets would bring it back under another name.

## Taken from n8n (N3)

- **What is not published yet.** In the editor's settings, a published workflow with changes lists
  them before Publish (`workflow::changes`): inputs added, changed or taken out; steps added, changed
  or taken out, by id (a container counts as changed only for its own fields); steps moved; and
  what counts as done or starts it.
- **Text from tools into values.** Expressions and scripts gain `parse_json(text)` (a JSON answer
  into a value to reach into), `to_json(value)` and `text.lines()` (lines without the blank ones).
  Everything else n8n has separate nodes for (filter, sort, limit, dedup, sum) is already a Rhai
  array method.

Not taken: pinning a step's result on the draft (G4.2). Steps tried one at a time already keep what
they made and are not run again while unchanged (memos), which is the part of pinning that saves
time; a pin kept across sessions would be one more thing that can be stale. And a plan before
drafting (G6.2): plan mode in chat already plans the work, and `/save-workflow` turns what ran into
a workflow.


## Started by a message (ADR-13)

A workflow can start when a channel (Telegram, Slack, WhatsApp) hears a message. This was left
out by ADR-9; it is taken from openbot (`/home/djan/Projects/openbot`, `workflow-triggers.ts`,
`*-matching.ts`), where chat-app events are the main way workflows start. The engine stays blind to
triggers (ADR-9 holds): the trigger only decides *whether* a published copy runs and *with what*.

### What the trigger is

A third variant of `Trigger`, beside `Manual` and `Schedule`:

```json
"trigger": {"message": {
  "channel": "telegram",
  "agent": "<agent id>",
  "from": "paired",
  "heard": "to_bot",
  "chats": [],
  "when": "message.text.starts_with(\"invoice\")",
  "reply": true,
  "inputs": {}
}}
```

- **channel**: `telegram`, `slack` or `whatsapp`. One trigger listens on one channel; a workflow
  that should hear two is two workflows, or one called by two (`flow`).
- **agent**: who it runs as, picked from the workflow's agents when the trigger is made (same rule
  as a schedule's agent, ADR-12). Publishing refuses an agent that is no longer on the list.
- **from**: `trusted` (the owner), `paired` (default) or `anyone`. `anyone` shows a warning in the
  form: strangers can then start it.
- **heard**: `to_bot` (default): messages to the bot, the ones a paired person's chat gets. `all`
  adds what the log keeps without being written to (`Heard::Overheard`: groups, Slack channels,
  the linked WhatsApp number's other chats). Commands and button presses never start a run.
- **chats**: chat ids or titles from the log (the same names `read_messages` gives). Empty: any.
- **when**: an optional Rhai condition over `message` (below), checked with the expression engine
  before anything starts. False, or an error, starts nothing (the error is logged once per
  publish, not per message).
- **reply**: for `to_bot` only. On: the run's result goes back to the chat as a reply quoting the
  message (the channel-reply-quote path), and a failed run says it failed. Off: nothing goes back
  except what the steps send themselves.
- **inputs**: fixed values for the workflow's own inputs, as a schedule has. Every input must bind
  at publish (`bind_inputs`), so a required input with no default and no value here is refused.

### What a run is given: `message`

The run's scope gets one more reserved name, `message` (added to `RESERVED`, beside `inputs`),
and scripts get it as a variable:

| field | |
|---|---|
| `text` | the words (a voice note's transcript, as the chat gets it) |
| `file` | the name of a file or picture sent with it, or empty |
| `channel` | `telegram`, `slack`, `whatsapp` |
| `chat`, `chat_name` | where it was: the id a reply or `send_message` uses, and its title |
| `sender`, `sender_name` | who sent it |
| `paired`, `trusted` | whether the sender is paired, and the owner |
| `id`, `at` | the message's own id and when it was sent (seconds) |

A manual or test run has no `message` unless the editor's test bar gives one (a text box and a
sender picker; the rest filled from the channel's last log row). A step that reads `message` in a
workflow without a message trigger is a check problem.

### Taint

`message` is outside text unless `trusted` is true: the engine marks it tainted as it marks a
tool's web read (ADR-4). So a step that sends, writes or runs a command after reading a stranger's
words waits for the owner's go-ahead, on the approvals channel (`docs/channels.md`, Approvals),
exactly as an agent turn would. This is the main safety line for `from: anyone`.

### Matching and starting

- **Where it hooks**: `App::log_heard` already sees every message the channel keeps
  (`src/channels/log.rs`). After it logs, it calls `App::message_triggers(kind, &heard)`, which
  checks an in-memory list of published message triggers. The list is rebuilt on load, publish and
  unpublish; it holds no rows of its own, so there is **no migration**: the trigger lives in the
  published definition like a schedule's does.
- **Taken, not shared**: a `to_bot` message that starts a run is not also handed to the agent's
  chat, so the person never gets two answers. The chat shows a muted line "Started workflow X".
  Overheard messages are only logged anyway, so nothing changes for them.
- **First match wins** when two triggers match the same message: the one published first. The
  editor warns when a new trigger overlaps one already live on the same channel with no `chats`
  and no `when`.
- **Starting**: through `launch_flow` with `started_by: "telegram: Ann in Accounts"`, no chat, and
  the same once-before-start approval check a scheduled fire does (`workflow_asks` +
  `guard::unattended`). That check moves out of `fire_workflow` into one function both call. The
  run is filed on the Runs page and the workflow's log.
- **One at a time, with a short queue**: a workflow already running (`wf_jobs`) queues the message
  (at most 10 per workflow, oldest dropped with a log line). When the run ends the next starts.
- **Loops and floods**: what the app itself sends is never heard (bot messages on Telegram and
  Slack; this device's sends on WhatsApp are left out already). On top of that, a trigger starts at
  most 30 runs an hour; past that it pauses itself and a toast says so. Republishing clears it.

### Publishing checks (added to ADR-9's)

The channel is connected, the agent is on the workflow's list, the inputs bind, `when` compiles,
and `chats` names chats the log knows (a warning, not a refusal: a chat may simply not have spoken
in 30 days). Unpublishing, or the channel being disconnected, stops matching; disconnecting does not
unpublish.

### Not taken

- Webhook triggers (openbot has them; our local hub could host one later, own ADR).
- GitHub or other event triggers: no channel of ours hears them.
- Edited and deleted messages, reactions: the adapters do not hand them over as `Heard`.
- Starting from a command (`/run`): `/run` already starts a workflow by name from a chat.

### Risks

- **An older app reading a newer definition**: serde fails on the unknown variant. Before this ships,
  `Saved` must read a trigger it does not know as `Manual` with the definition marked "made by a
  newer Oido" and refused for publish. Small, and it is the first step of a format version.
- **Stealing the chat**: a broad `to_bot` trigger with no `when` takes every message from the
  agent's chat. The editor names this plainly under the trigger ("Every message to the bot on
  Telegram from a paired person will run this instead of reaching the chat").
- **`message` is reserved only with a message trigger**: there a step may not bind it; anywhere
  else it is a name like any other, so no saved workflow needs renaming.

## Typed answers from an agent (ADR-14)

`generate` already asks for typed `reply` fields, checks the reply (`engine::read_reply`) and asks
again up to `RETRIES` with what was wrong (`asked_again`). Openbot makes the same promise for its
agent steps (a `workflow_answer` tool the agent calls until the answer fits). Ours has three gaps:

1. **Ask an agent (`delegate`) answers in free text only.** Later steps cannot read `answer.total`.
2. **No choice, no optional field.** A value that must be one of a few, or may be left out, is
   written as text and checked by hand in a later `if`.
3. **Scripts' `generate(#{..})` has no `reply`.** A script cannot get a checked object.

### Field kinds

`FieldKind` gains `Choice`, and `Field` gains two fields:

```json
{"name": "priority", "kind": "choice", "options": ["low", "normal", "urgent"]}
{"name": "due", "kind": "text", "optional": true}
```

- `choice` takes one of `options` (1 to `MAX_OPTIONS`, distinct). Matching ignores case and
  surrounding space; the value kept is the option as written. The prompt lists the options.
- `optional`: a missing or `null` value is kept as `()` / `null`, never as `""`. Templates show it
  as empty, and `if` can test it. A required field that is missing still fails the reply.
- Numbers: `0x1A`, `NaN`, `inf` and `1e999` are refused (already so: Rust's float parse plus
  `Number::from_f64`; now tested). A `list` given one string stays a list of one (unchanged).

### Ask an agent with reply fields

The `delegate` step takes `reply` as `generate` does (editor: the same Reply fields box, under the
agent and task). With fields, and **Background off**:

1. The task the agent gets ends with the REPLY FIELDS block and one line: "End your answer with
   one JSON object holding these fields." The agent works as usual, with its own tools.
2. Its final answer goes through `read_reply`. If it fits, that object is the step's result; the
   agent's whole answer stays in its own run on the Runs page.
3. If it does not fit, the agent is **not** run again (it may already have acted). Instead one
   shaping call, like a `generate` with fields, with the agent's answer as DATA and the instruction
   "Take these fields from the answer. Use null for an optional field the answer does not give."
   It gets the usual `RETRIES`. Still no fit: the step fails and says which field and why.
4. The shaping call uses the workflow agent's model and is counted in usage like any step.

Background on with reply fields is a check problem ("a background agent's answer is never waited
for"). The answer is outside text if the agent read any, which the delegated run already tracks.

### Scripts

`generate("...", data, #{score: "number", tags: "list", priority: ["low", "high"],
due: "text?"})` returns a checked map (pass `()` as data when there is none: the two-argument form
already means instruction and data). A list value means a choice, and a
trailing `?` means optional. The same map on `delegate(#{agent, task, reply})`. The script checker
(`script_check.rs`) types the result as a closed map of those fields, so completion offers them.

### Not taken

- Openbot's answer tool for the agent to call until its answer fits. It needs a new tool in every
  delegated agent's set and a step id threaded through the turn. Answer-then-shape gets the same
  result without either, and never runs the agent twice.
- Nested objects as a field kind (`of` already holds what was *found* for the editor; asking for
  them is a later step if lists of text prove too thin).

## Channel sends from steps (ADR-15)

A step can call any of a connected channel's tools (`mcp__telegram__send_message`, `send_file`,
`list_contacts`, `read_messages`), like any MCP tool. What a list or read gives back is outside
text, the same as any MCP tool's result.

- **Taken at the start, not asked of the app.** When a run starts, `prepare_flow` copies what each
  channel it uses needs: the paired people, recent chats from the log (so `to` can name one by its
  title), the sign-in, and the channel's outbox. The run's worker sends from that copy
  (`channels::tools::Reach`), with no access to the app or the database. Asking the UI thread for
  each call would need a second request-and-answer path and could block. The cost is that someone
  paired or unpaired mid-run is not seen until the next run, and `read_messages` sees only what
  was heard before the run started. A run started by a message already has that message. On
  Slack, reading a chat also asks Slack for its history, from the worker. If the bot stops, the send fails as
  the step's error: "the Telegram bot stopped".
- **One set of rules for `to`.** Chats and steps use the same recipient lookup and the same checks
  for messages and files.
- **`to` left out.** In a run started by a message, it means whoever sent that message on that
  channel. Otherwise it means the one paired person marked as trusted, as in chats.
- **No extra permission.** As with other MCP tools, the agent does not need to have been given the
  channel's tools. The approval before the run covers them. The chat-only rule ("reaches only the
  person you talk to") does not apply, since no chat is involved. A file is looked for in the
  agent's working folder, and the guard's blocked places apply to it.

## Phases (ADR-13, ADR-14)

| | What | Proof |
|---|---|---|
| T1 | `FieldKind::Choice`, `optional`, stricter numbers; editor Reply fields box gets both | `read_reply` unit tests; demo scene `workflow-reply-fields` |
| T2 | `reply` on `delegate` (answer, then shape); check problem with Background | engine test with a faked agent answer that fits and one that needs shaping |
| T3 | `reply` on script `generate`/`delegate`, checker types | `script_check` tests |
| M1 | `Trigger::Message`, unknown-trigger fallback, `message` scope + taint, publishing checks, editor trigger form | definition and publish tests; scene `workflow-trigger-message` |
| M2 | Matching in `log_heard`, taken-not-shared, launch with approval check, queue, rate cap, reply back | `channels` tests driving `Heard` through a fake channel |
| M3 | Overlap warning, editor test bar with a sample message, live test on Telegram | live run on the real bot |

**As built T1** (2026-12-11): `FieldKind::Choice` ("one of a list") with `Field.options`, and
`Field.optional`, both skipped in JSON when unset so older definitions read the same. Validation:
a choice needs 1 to 20 options, distinct ignoring case and space. In the editor each reply row has an
**Optional** switch, and a choice row an "Options, apart by commas" box (`ReplyRow::of`/`field`,
`Target::ReplyOptions`). The agent `script` tool's description names the new kinds. Scene
`workflow-reply` shows all three.

**As built T2** (2026-12-11): in the engine's `tool` arm, a `delegate` with `reply` gets the
REPLY FIELDS block added to its task; the answer is read with `read_reply`, else shaped by up to
`RETRIES + 1` calls (`SHAPE_ANSWER`). `takes("tool")` now allows `reply`; `validate` refuses it on
any tool but `delegate`, and on a background one. Editor: `Node::takes_reply` shows the same
Answer as fields box on AI Agent, with its own help line. Scene `workflow-agent` shows it.

**As built T3** (2026-12-11): `definition::fields_of_map` / `map_of_fields` read and write the
short form. The script runtime takes a third `generate` argument and a `reply` key on `delegate`
only (any other tool keeps a `reply` argument of its own); the key is taken out before the tool
runs, and refused on a background agent. Engine and scripts share `ask_shaped`,
`task_with_fields` and `fields_of_answer`. The checker types the result as a closed map
(optional fields `Any`) and says where a reply map is written wrong; steps → script now writes
reply maps instead of the old "Reply with only a JSON object" + `parse_json` workaround. A paused
script's journal still matches a `generate` without fields.

**As built M1** (2026-12-11):
- `Trigger::Message(MessageTrigger)` with `Senders` (trusted/paired/anyone) and `Heard`
  (to_bot/all); `reply` defaults on. A last `#[serde(untagged)] Newer(Value)` variant keeps a
  trigger this build does not know, so it is saved back unchanged and publishing it is refused
  ("made by a newer Oido"). v0.8.7 and older still fail to read a message trigger: that cannot be
  fixed backwards.
- `agent` may be empty in a draft. Publishing fills it, in the live copy, with the picked agent
  while it is still on the workflow's list, else the runner (as a schedule does). Publishing also
  needs the channel connected and the inputs to bind.
- `validate` makes `message` visible to every step when the trigger is a message, refuses a bind
  named `message` there, and checks the channel, at most 20 non-empty chats, and that `when`
  compiles over `message`.
- `engine::execute_with(def, inputs, Some(&Started { message, outside }), env)` puts `message` in
  scope and marks it tainted when `outside` is set; scripts get it as a constant
  (`script::run_with`, kept in the pause journal for resume), with every call after reviewed. A
  `flow` step's workflow does not see `message`, only what it is given. Nothing calls
  `execute_with` with a message yet: M2 does, from the channel.
- The script checker knows `message` (`script_check::message_ty`, a closed map) when the editor's
  trigger is a message.
- Editor: `TriggerEdit.kind` (Manual/Schedule/Message/Newer) replaces the schedule flag. The
  trigger form adds Message: channel, Runs as, From (with a warning for anyone), Hears, chats,
  Only when, the reply switch, the "every message will run this" warning, and the inputs. The
  graph's start node shows a chat icon. Scene `workflow-trigger-message`.

**As built M2** (2026-12-11), in `src/channels/triggers.rs`:
- The hook is in `channel_heard`, after the message is logged and before `hear`: a message to the
  bot that a trigger takes never reaches pairing, codes or the agent's chat. So a stranger whose
  message fits an `anyone` trigger is not asked to pair. No "Started workflow X" line goes in the
  chat: the chat never has the message.
- What a run reads as `message` is built from `Heard::Message` (to the bot; `chat_name` empty) or
  `Heard::Overheard` (the log's row). `paired`/`trusted` come from the channel's paired people;
  `outside` is set unless `trusted`.
- Matching: published workflows whose live trigger is a message on that channel, oldest
  publication first; `heard`, `from`, `chats` (chat id, chat title or the sender's name, ignoring
  case and a leading `#`), then `when` through `expr::holds` (an error is no, and is logged).
  Messages older than 10 minutes (heard on reconnect after Oido was closed) start nothing.
- Starting: `approve_unattended` (moved out of `fire_workflow`, which now uses it too) asks once at
  the workflow when its steps use a tool the agent approves; then `launch_flow_with` runs the
  published copy with `Go::Started`. The run is filed like any other, `started_by` reading
  "Telegram: Ann in Accounts".
- One run at a time through `wf_jobs`; up to 10 messages wait (oldest dropped). 30 starts in an
  hour pause the trigger (`MessageRuns.paused`) with a desktop notification (toasts are not on
  main yet); the message that tripped it goes on to the chat. Publishing again clears it.
- Reply: the run's output (or "Done." when empty, or "⚠️ X failed: why") goes back quoting the
  message, to the place it came from.
- Not yet: a voice note's transcript as `message.text` (it has only the caption), the overlap
  warning and the editor's sample message (M3).

**As built M3** (2026-12-11):
- Voice notes: `trigger_on` leaves a voice note alone while local voice is on; once `hear` has
  its words it matches again with them as `message.text`, and only goes on to the chat if nothing
  takes it. Limit: a stranger's voice note never fits (`hear` stops strangers before
  transcribing); a voice note with voice off matches by its caption.
- Overlap: the trigger form lists the other published workflows listening on the same channel
  ("a message that fits more than one starts only the one published first"). It does not work out
  whether two triggers could really both fit.
- Testing: the trigger form has "A message to test with". Execute workflow (and run-one-step)
  give it as `message`, as from you (trusted, so not outside text); when "Only when" is false for
  it the run still goes, with a note saying a real message like it would not start it.
  `execute_through` now takes the message too.
- After the first live try: a trigger that hears every message only watches. It runs, but
  never takes a message to the bot from the chat and never replies (no double answer). Only a
  to-the-bot trigger takes the message and answers it.
- Still to do: a live test on the real Telegram bot.

T-phases first: small, and M2's reply (`reply: true`) is better with a typed answer to send.

## Pinned results for development (ADR-16)

Supersedes the "Not taken: pinning" note under N3. Memos already skip unchanged steps while
trying steps one at a time, but they live only in memory, die with any edit to the step or the
inputs, and a full **Execute workflow** never uses them. Building a workflow against a slow or
costly tool (ClickUp search, Gmail, an agent) still means calling it again and again.

### Requirements

- Pin a step's result from a test run; later test runs use it instead of running the step.
- Unpin one, or all.
- Pins are for development only: **a published run never reads a pin**, from any starter (Run
  button, `run_workflow`, schedule, message trigger, a `flow` step calling it).
- Pins outlive closing the editor and restarting the app.
- A pinned step makes no call: no tool, no model, no approval, no side effect (a pinned "send
  email" sends nothing).
- Guardrails still hold: a pinned value that came from outside stays outside text.

### Decision

**Pins sit beside the draft, never inside the definition.**

- Stored in a new column `workflows.pins` (JSON, migration 039): step id → `{ value, tainted,
  step, pinned_at }`, where `step` is the step as it was when pinned and `tainted` is its
  taint names and reasons, as a memo keeps them. Step ids are unique (`validate`), so the id is
  the key.
- Publish copies `definition` to `published` and never reads `pins`. Export/Copy, Paste, the
  "not published yet" diff (`workflow::changes`) and Revert never touch them.
- The engine takes pins only through the test-run entry (`execute_through` and the editor's full
  test run gain a `pins: &Pins` argument). `execute`, `execute_with` and `resume`, which every
  published starter goes through, have no such argument, so a published run cannot pin even by
  mistake. A test that runs a published workflow with pins saved checks this.
- **Where a pin may sit:** any step not inside a `for_each` or `while` (those run once per
  round, so one value would lie). A step inside `parallel`, `if`, `switch` or `try` runs at most
  once, so it may be pinned. Pinning a container (a whole loop, a branch block) skips everything
  in it and binds what it gave.
- **A pinned step when reached:** binds its value, restores its taint, writes a log line marked
  `pinned` with the value as output and 0 ms, and goes on. A `wait` step cannot be pinned.
- **Precedence:** pin, then memo, then run.
- **Staleness:** a pin is kept and used even when the step or the inputs changed since; the
  editor marks it "step changed since pinned" when the step differs from the one stored.
  Inputs are not checked: pinning exists so the upstream data stays fixed.
- **Clean-up:** saving the draft drops pins whose step id is gone. Deleting the workflow drops
  the row. Renaming a step's id loses its pin.
- **Size:** a value over 256 KB of JSON is refused, with the reason.
- **Secrets:** pinned values go through the same redaction as run records before they are
  stored, so a secret is kept as its placeholder (N1). Known ceiling: a step downstream then
  sees the placeholder, not the secret.
- Script workflows: not in scope; their dry run already answers a call with a chosen result.

### UI

- Step window, Output pane: **Pin** when there is a result to keep; once pinned, the pane reads
  "Pinned · <time>" with **Unpin**, and an amber note if the step changed since.
- Graph: a pin mark on the node's square. Logs: a pin icon on the row and "pinned" instead of a
  time.
- Beside **Execute workflow**: **Unpin N** (unpins all), shown while any pin exists; its help says
  pins stay on the draft and the published workflow runs every step live. (Not in the top bar:
  it is full, and pins matter to the test run.)

### Alternatives considered

- **Persist memos instead.** They drop on any edit and are top-level only; making them sticky is
  pinning under another name, with worse rules.
- **Pins inside the definition (n8n's `pinData`).** One blob to save, but then publish, export
  and the diff each have to strip them, and one missed path ships dev data live.
- **A separate `workflow_pins` table.** Row-level updates, but one more table and join for a map
  that is always read and written whole with the draft.

### Trade-offs

Stale data is possible by design; the marks and the header count are the defence, and published
runs are unaffected whatever is pinned.

### Risks

- Forgetting a pin and trusting a test run: header count, node marks, "pinned" in the log.
- A pinned value shaped unlike what the tool now returns: the changed-since mark covers config
  changes, not upstream API changes. Unpin and run to refresh.
- Pinned outside text: taint is stored with it, so the guard still asks downstream.

### Phases

- **P1:** migration, `Pins` type and store, engine skip with taint, test entry points, Pin/Unpin
  in the Output pane, graph and log marks, header count with Unpin all, publish note. Tests:
  pinned step not called; taint kept; pin inside a loop refused; published run ignores pins;
  clean-up on save.
- **P2:** edit a pinned value as JSON (checked before saving); pin from a Logs row; pin a step's
  result from a saved run record.

### As built in P1

- `engine::Pin` / `Pins`; `engine::execute_test` is the only entry that takes pins, reached only
  by `Go::Test`, which only the editor builds. `execute_through` is now a test helper over it.
- A pinned step's log line has `pinned: true`; it is skipped before `wait`/container/attempts,
  binds its value, and its `outside` reason becomes the step's taint.
- What gets pinned is the whole value: a test run keeps `Outcome::values` (each step outside a
  loop, by id; memos carry theirs on), because the log's lines are cut at 4000 bytes. A step
  with no value from the last test run cannot be pinned: "Execute this step first".
- Taint of a new pin is the whole test run's `outside` (conservative; a pin made with no test
  result shown is marked outside). Per-step taint would need it on the log line.
- `workflows.pins` (migration 039), `Store::workflow_pins` / `set_workflow_pins`; each string in
  a value goes through `guard::secrets::redact` on the way in. Saving the draft drops pins of
  steps that are gone (`App::tidy_pins`).
- Tests: `a_pinned_step_is_not_run_its_value_and_taint_go_on_and_only_a_test_run_reads_pins`
  (engine), `pins_round_trip_beside_the_draft_with_secrets_hidden_and_never_in_the_live_copy`
  (store), `a_pinned_result_stands_for_its_step_in_test_runs_is_kept_and_goes_with_the_step`
  (app).
