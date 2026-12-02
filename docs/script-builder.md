# Script builder

A workflow can be written as code: a Rhai script whose tool calls are typed, checked in the editor
before it runs, and gated like every other tool call. It is a second way to write a workflow, for
people who would rather type than stack cards.

Status: agreed 2026-12-02 (interview). **P1–P3 built** on `feat/script-builder` (no PR yet). Builds on
`docs/workflow-builder.md`; read that and `src/workflow/mod.rs` first.

## What exists today

- A workflow is a tree of steps (`Definition.steps`), built in the card/graph editor or learned from
  a chat. Tool arguments are typed fields from the tool's JSON schema; `{{name}}` references have
  completion.
- A `code` step runs a Rhai snippet over values in scope (`workflow/expr.rs`): no tools, 1M
  operations, 10 s.
- The agent's `script` tool (`flows.rs`) takes a JSON list of steps, runs it once and is never kept.

Missing: writing a whole workflow as code, with tools callable from it, and an editor that helps.

## Requirements

Functional

- A workflow kind `script`: the body is Rhai source instead of steps. Same list, inputs form,
  publish, schedule, runs, `run_workflow`, agent picker, run logs.
- Callable from a script: the step tools (`shell`, `web_fetch`, `read_file`, `write_file`,
  `edit_file`), `delegate`, TypeSafe tools, MCP tools; `generate`, `decide`; `run_flow`;
  `ask` / `wait` (P3). The script's last value is the result.
- Tool calls take a map: `shell(#{ command: "ls" })`,
  `mcp::github::list_issues(#{ repo: "a/b" })`. `tool("exact_name", #{..})` reaches a tool whose
  name Rhai cannot spell (an MCP tool with `-`).
- Editor: code box with syntax colours, inline problems, completion of tools / their arguments /
  variables / result fields, a signature popup with the tool's description.
- Dry run: tools that only read run for real; writes, shell and unknown MCP tools ask run or skip
  with a made-up result; models run for real.
- Run view: the call timeline (each call with its arguments, result, time and line).
- Agents run saved scripts; a chat can be saved as a script; the `script` tool takes Rhai; the
  editor can ask a model to write or fix code from the problems.
- A step workflow can be turned into a script (one way).

Non-functional

- **Checked before it runs.** Unknown tool, unknown or missing argument, wrong literal type, unknown
  variable, unknown field on a known shape: all shown in the editor and refused at save.
- **Same gate.** Every call goes through `Env.tool`, so guardrails, approvals and hooks see it.
- **Bounded, stoppable.** 10M Rhai operations, 500 calls per run, time spent in tools not counted;
  Stop ends it at the next operation.
- **Sandboxed.** No imports, no `eval`, no file or network access except through tools.

Non-goals (v1): `parallel` in scripts, script → steps, user-declared types.

## Design

```mermaid
graph TD
  Editor["Script editor (code box, checker, completion)"] -->|Definition.script| Store[(workflows table)]
  Store --> Exec["engine::execute"]
  Exec -->|steps| Walk["step engine"]
  Exec -->|script| Script["workflow/script.rs"]
  Script --> Thread["Rhai on a scoped thread"]
  Thread -->|call request over channel| Disp["dispatcher (run thread)"]
  Disp -->|Env.tool / Env.model / Env.flow| Gate["guard + tools"]
  Disp --> Log["StepLog per call (timeline)"]
```

- `Definition.script: String`. Non-empty means a script workflow and `steps` must be empty. Kept in
  the same JSON column: no migration.
- `engine::execute` hands a script to `script::run`; a `flow` step into a script workflow does the
  same, and `run_flow` from a script into a step workflow goes back to the step engine.
- Rhai's registered functions must be `'static`, and `Env` borrows. The script runs on a scoped
  thread; each call sends a request down a channel and blocks on a reply. The run thread owns `Env`,
  makes the call, writes the log line and answers. No `unsafe`, and the dispatcher is where the
  journal (P3) lives.
- MCP calls: the script's AST is walked for `mcp::server::tool` calls and a static `mcp` module is
  built with just those, each forwarding `mcp__server__tool`.
- Call-order taint: after any call whose result is outside text, every later tool call is passed
  `outside`, so the guard reviews it.
- A tool's error is a Rhai error: `try { } catch (e) { }` catches it; uncaught it fails the run at
  that line.

## ADRs

### ADR-1: A script is a workflow kind, not a new entity
Accepted. Reuses list, inputs, publishing, schedules, runs, agent access and `run_workflow`.
Alternatives: own Scripts page (duplicates all of that); a bigger `code` step (no place for inputs,
runs, schedules). Cost: `Definition` has two bodies; `validate` enforces one.

### ADR-2: Rhai, not a new language or JavaScript
Accepted. Already embedded, sandboxed and bounded for conditions and `code`. Types are not in the
language, so checking is our own pass over its AST (`internals` feature). Alternatives: a typed DSL
(parser, tooling, docs to build); JS via QuickJS (new dependency, harder sandbox).

### ADR-3: Calls take a map
Accepted. Keys are checked against the tool's schema, order does not matter, optional arguments are
left out. Positional calls break when a schema changes order.

### ADR-4: Modules on, file resolver off
Accepted. `mcp::server::tool` needs Rhai modules, so `no_module` is dropped. The module resolver is
set to `DummyModuleResolver`, so `import` finds nothing and a script still cannot read a file.

### ADR-5: Call-order taint
Accepted. Per-value taint through Rhai operations is a large change and slow. Once outside text has
come in, later tool calls are all reviewed. Over-careful, never under.

### ADR-6: Pause by replay journal (P3)
Accepted. Rhai cannot snapshot a running script. Every call's result is journaled; after a restart
the script runs again from the top, journaled calls answer at once, and it goes on at the pause.
Scripts must be deterministic: no clock or randomness except journaled `now()` / `random()`. A
script changed while paused cannot resume.

### ADR-7: Types are inferred, unknown is `any`
Accepted. Types flow from literals, tool schemas, learned result shapes, `let`, fields, loops and
branches. Anything not known is `any` and never an error, so the checker never blocks valid code.

## Phases

- **P1 Run.** `Definition.script`, `script::run` (tools, `generate`, `decide`, `run_flow`, `tool`),
  dispatcher, taint, limits, call timeline in the existing run log; editor: New script, code box
  with colours, Check (parse, unknown tool, argument keys and required arguments from schemas);
  test run, publish, schedule, `run_workflow` through what exists.
- **P2 Help.** Inference checker live as you type, completion, signature popup, dry run, learned
  result shapes.
- **P3 Pause + AI.** `ask` / `wait` with the journal persisted, steps → script, chat → script,
  `script` tool takes Rhai, editor "ask AI to fix".

## As built (P2)

- Checker in `workflow/script_check.rs`: `Ty` (closed maps from shell / map literals / schemas with
  `additionalProperties: false`; open from learned results), walk over the main body; the script's
  own `fn` bodies get only the plain call check (Rhai does not expose them).
- Completion and the call help hang in a card at the caret: an empty mark is placed where the caret
  is drawn (lines measured as they wrap) and the card is anchored to it. Keys: ↑↓, Tab/Return, Esc; Tab without a list indents, Return
  keeps the indent.
- Learned result shapes live for the session (`App::wf_shapes`), from test and dry runs.
- Dry run: MCP tools count as reads by name (`get_`, `list_`, `search_`, …); everything else that
  is not `read_file`, `web_fetch` or TypeSafe asks. With no window (tests, headless) it skips.

## As built (P3)

- `ask("…")` gives `true` when approved; declined, it throws `You declined: …`, which a `catch`
  can handle. `wait(n)`: up to `INLINE_WAIT` seconds it waits in place, longer it pauses with a
  time to go on. Both use the step engine's waiting runs (`Snapshot` + `workflow_waits`).
- `Snapshot.journal` holds the inputs and every call's what/args/result. On resume the script runs
  from the top; each call must match its entry or the run fails as changed. A pause ends the
  script through the progress hook, so `catch` cannot keep it.
- A sub-workflow (`run_flow`, or a `flow` step into a script) that waits is still refused.
- Steps → script (`workflow/to_script.rs`, "Write it as a script…" in the settings, asks twice):
  each kind written as Rhai; shell values through `quoted(v)` / `quoted(v, "\"")`, matching the
  step engine's quoting. Differences, said in the code: `parallel` branches run one after another,
  `try` does not wait between attempts. Every bundled example converts to code that checks clean.
- Ask AI (`workflow/script_ai.rs`): the runner agent's model gets the script rules, the tools as
  one-line signatures (first 150), the inputs, the code, its problems and what was asked; its code
  is checked and asked for again (3 tries) while problems remain. It replaces the code as one
  edit, so one Undo takes it back. "Fix problems" asks with no instruction.
- The agent's `script` tool takes `code` (Rhai) as well as `steps`. Code is checked against the
  tools before it runs and refused with the problems ("nothing ran"); `ask` is refused. The
  list-and-judge prompts still show the `steps` form, which they are tuned on.
- Chat → script is a chat saved as a workflow (as before), then "Write it as a script…".

## Risks

- Rhai `internals` API is marked volatile: pin the version; the AST walk is in one file.
- Thread per run: cheap, but a script stuck in a tool holds it until Stop reaches the tool.
- A user's script may hammer a tool in a loop: the 500-call cap and the guard bound it.
