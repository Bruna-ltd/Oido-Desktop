# Script builder

A workflow can be written as code: a Rhai script whose tool calls are typed, checked in the editor
before it runs, and gated like every other tool call. It is a second way to write a workflow, for
people who would rather type than stack cards.

Status: agreed 2026-12-02 (interview). **P1–P3 built** on `feat/script-builder` (no PR yet). **P4 (`make_script`) agreed 2026-12-03**, P4.1–P4.2 built. Builds on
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
  `ask` / `wait` (P3). The script's last value is the result. `generate(instruction, data,
  reply)` and `delegate(#{ agent, task, reply })` take a reply map for a checked answer (ADR-14
  in `docs/workflow-builder.md`).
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

## P4: `make_script`, an AI that builds a script to rerun

Agreed 2026-12-03 (interview). Asked for "a script I can rerun", a local model wrote Python: the
agent had `script` (runs Rhai once, saves nothing) and `teach_workflow` (saves the chat's past calls
as steps), and nothing for "make me something to rerun". `make_script` is that tool.

**Tool.** `make_script {goal, name?}` (P2 adds `update?`). Every agent has it. Its description says
to use it whenever asked for a script, an automation or something to run again, and not to write
Python or bash for the person unless they ask for a file in a language.

**Pipeline** (the agent waits; Stop cancels between stages):

1. *Candidates*: every tool the person has (built-ins, connected MCP servers and extensions,
   TypeSafe, `browser`), as the script editor lists them, not only the calling agent's.
2. *Filter*: TypeSafe, the goal once and one Noul per tool in batched requests, "would a script that does the goal need to call the tool?"; kept at
   ≥ `KEEP` (0.5). The five core built-ins always stay; a call that fails keeps its tool. No
   TypeSafe: no filter, the writer sees the list capped as Ask AI does.
3. *Write*: one separate call to the agent's model with its own instruction (Rhai, how tools are
   called, the kept tools' signatures, inputs with defaults from the goal, no Python). Reply: a
   `json` block (name, summary, inputs) and a `rhai` block. The checker's problems go back for up
   to 3 tries, as in Ask AI.
4. *Test*: the script runs with its default inputs as a dry run: reads and `shell` are real (the
   guard asks on risky commands in the chat), writes, sends, MCP tools that are not reads by name
   and browser actions that change a page are faked with a marked placeholder.
5. *Judge*: TypeSafe `yes_no` over goal + result + call log (faked calls marked), "does this run do
   the goal?"; passes at ≥ `PASS` (0.7). No TypeSafe: the agent's model answers yes or no. Failed,
   errored or unrunnable (a tool it cannot reach), the writer gets the code, the result, the error
   and the score, and writes again: `ROUNDS` (3) in all, then nothing is saved and the agent is told
   why.
6. *Save*: a script workflow, added to the calling agent's workflows; a taken name gets " 2". The
   agent hears the name, summary, inputs, test result and score, and the tools the script uses that
   the agent was not given.

### ADR-8: A separate, single-purpose call writes the script
Accepted. The writer is its own call with its own instruction and only the tools that matter, not
the chat agent's context. A chat model given 100 tool schemas and a long chat writes worse code
than one call that only writes Rhai. Cost: the chat's context does not reach the writer; the agent
puts what matters in `goal`.

### ADR-9: All the person's tools, shown in the result
Accepted. Candidates are all the person's tools, so a script may use one its agent was never
given. The guard and approvals still apply when it runs, and the result names such tools, so it is
seen. Alternative (agent's tools only) was safer but made scripts weaker than the editor.

### ADR-10: Test is a dry run with real shell
Accepted. Reads and shell are real so the judge sees real data; writes and sends are faked so a
test cannot email or overwrite. Cost: output after a faked write is placeholder text; the judge is
told which calls were faked.

### As built (P4.1)

- `workflow/make_script.rs` (no app): `pick` (TypeSafe per tool, 8 at once, core built-ins kept,
  failures kept), `SYSTEM` / `message` / `read` (a `json` head and a `rhai` block, either order) /
  `write` (check + inputs-need-defaults, 3 tries), `defaults`, `report` (result, calls, faked
  ones said), `JUDGE` / `JUDGE_SYSTEM` / `yes`.
- `script_maker.rs` (app): stages hop between worker and UI thread: pick + write on a worker →
  `prep_run` for the written script with `Prep.dry` (shell and browser reads real, the rest gives
  `FAKED`) → `spawn_flow` test → judge on a worker → save or write again. A script that cannot be
  prepared (tool unreachable, no account) counts as a failed round, said to the writer.
- Saved published as made, listed for the calling agent; usage counted as a workflow's.
- The `script` tool's description points to `make_script` for something to run again.

### As built (P4.2)

- `Running.stage`: a line the chat shows under a running tool call. `make_script` sets it at each
  stage: "Picking tools n/N" (TypeSafe's progress, by batch), "Writing the script (round n of 3)",
  "Testing, writes faked (round n): k calls, last …" (from the run's watch), "Judging…".
- `make_script {update: "<name>"}`: one of the agent's script workflows; the writer starts from its
  code ("THE SCRIPT NOW … change it"). Saved in place: only the code, inputs and summary change, its
  trigger stays. A steps workflow is refused.
- Both new and changed scripts are saved as a draft and then go live through `publish_workflow`, so
  validation and a trigger's schedule work as from the editor; if publishing fails the agent is told
  it was kept as a draft.

### P4.3 first live run (Script Kitty, local model, 2026-12-03)

The agent now calls `make_script` (3 times), each run all 3 rounds, nothing saved. Seen: a working
script judged 0.64 (it gave one sentence, not the headlines); `regex_extract(...)`, a function that
does not exist, failing only in the test; the judge and the agent shown pages of site menus. Fixed:

- The checker flags calls to functions and methods that do not exist (`there is no function x`,
  `there is no method .length()`), from the runner engine's own list (rhai `metadata` feature),
  so the writer mends them in its tries instead of losing a round.
- `report` takes how much of each call to show: 1500 characters for the writer, 300 for the judge
  and for what the agent is told.
- The writer is told there is no regex extraction or HTML parser (use `generate` to pick items out of
  a page) and that the result must hold the items the goal asks for.

Second live run: the agent wrote "a Python file using requests and beautifulsoup" into `goal`; the
writer obeyed with Rhai that wrote that file (faked in the test, empty result, judged 0.12). Two
of three calls ended with the provider cutting the writer's reply ("connection ended"), each after
about 4 minutes (hundreds of tools to pick from first). Fixed: `goal` is said to be what to do, not
how (no languages, libraries, files); the writer ignores a request for code in another language
and never writes code into a file; a failed writer or judge call is tried once more.

Tool picking is now batched: TypeSafe reads the goal once (`state`) and answers one Noul per tool
in the same request (`typesafe::probabilities`), up to 60,000 characters of questions per request
(the request limit is 64k tokens, and there is no cap on the number of questions). Batches run
in parallel; a failed batch keeps its tools. A few hundred tools is one to three requests, not one
call per tool.

Third live run: the first call's script was good (9 articles, title, link and summary each) and
was still not saved; the verdict sat at the end of the failure message and was cut off. The goal
also held what one run cannot show ("handle network errors gracefully"). Changed:

- The judge asks TypeSafe three judgments in one request over named fields (`goal`, `result`,
  `calls`, and a `note` that error handling cannot be seen in one run): does `result` give what
  `goal` asks for, does it hold real content, is it an error message. Code decides: passes at
  ≥ 0.7, ≥ 0.5 and ≤ 0.3. No TypeSafe: the model's yes/no as before.
- The verdict comes first in what the writer and the agent are told; the agent sees up to 1200
  characters of the result.
- The writer lets `generate` (or a team member through `delegate`) do the reading in one step and
  asks it for the finished answer; code parses only values a later call needs, skipping empty ones.

Fourth live run (Script Kitty on Claude Haiku 5.5): saved first time, judged 0.91, and the script
is the intended shape: `web_fetch` the site, one `generate` that lists the newest articles with an
English summary and link, `count` and `site` as inputs. The local model's failures were the model's.

P4.3 tuning: `script_maker::probe` (ignored tests) asks the live API the filter's questions over
the built-in and extension tools, and the judge's over six crafted runs (a good list, one sentence,
keywords, an error, category links, only a faked file write). Run with
`TYPESAFE_API_KEY=… cargo test typesafe_probe -- --ignored --nocapture`.

### P4 phases

- **P4.1** pipeline end to end: tool, filter, writer, dry-run test, judge, save, result.
- **P4.2** live stage card in the chat (picking tools n/N → writing → testing → judging → saved),
  `update: <name>` starting from that script's code.
- **P4.3** live check on a local model (Script Kitty), tune `KEEP` / `PASS`.

## Risks

- Rhai `internals` API is marked volatile: pin the version; the AST walk is in one file.
- Thread per run: cheap, but a script stuck in a tool holds it until Stop reaches the tool.
- A user's script may hammer a tool in a loop: the 500-call cap and the guard bound it.
