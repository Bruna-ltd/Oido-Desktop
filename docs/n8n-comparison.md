# n8n and Oido workflows: what to adopt, what to skip

A comparison of n8n's workflow model, execution, expressions, authoring loop and editor against
Oido's tree workflows, and a ranked list of things worth taking.

Status: 2026-11-29. Items 1, 2, 3, 6, 8 (narrowed) and 9 of section 6 are built; see "Taken from
n8n (N1)" in `docs/workflow-builder.md`. Item 7 was dropped there, with the reason. Item 5 (run to here / run this step) already existed
before this document: the step panel has **Execute step** and **Run what comes before**
(`engine::execute_through` with memos), so G4.1 and G4.3 are not gaps. Items 4, 12 and the
export/import half of 13 are built too ("Taken from n8n (N2)"); path autocomplete (G3.2) already
existed. Items 10 (functions, not `set` presets) and 15 are built ("Taken from n8n (N3)"); 11 and
14 were dropped there, with the reasons. Read
`docs/workflow-builder.md` first: it is the authority on what Oido's engine does, and this document
does not propose changing its ADRs. Where a recommendation would break ADR-2 (tree, not graph) or
ADR-3 (Rhai), it says so and proposes the tree-shaped form instead.

Method: n8n 2.49.0 source in `/home/djan/Projects/n8nClone/n8n`, read from `packages/workflow`,
`packages/core`, `packages/frontend/editor-ui`, `packages/nodes-base`, `packages/@n8n/workflow-sdk`
and `packages/@n8n/ai-workflow-builder.ee`, with a REA static pass over
`packages/workflow/src` (140 files, 1,078,228 bytes, 114,042 AST nodes, 2,725 findings, no parse
failures). Oido facts come from `src/workflow/` and `docs/workflow-builder.md`. No runtime
behaviour was observed on either side: n8n findings are static, and Oido's are from its own code and
tests.

---

## 1. The two models in one page

| | n8n | Oido |
|---|---|---|
| Shape | Free directed graph of typed nodes (`nodes[]` + `connections`) | Tree of steps; containers own child lists |
| Node identity | `name` (unique string) + `id` (uuid) + `type` + `typeVersion` | `id` + `kind` string + `bind` |
| Data between nodes | Array of items per output: `INodeExecutionData[][]`, each `{json, binary?, pairedItem?, error?}` | One JSON value per step, named by `bind` |
| Repeated work | Node runs once per incoming item, or once (`executeOnce`); a node may run many times per execution (`runIndex`) | Explicit `for_each` / `while`; one result per round, `collect` to shape it |
| Branching | `If` (two outputs), `Switch` (n outputs), each a connection | `if` (`then`/`else`), `switch` (`cases`/`default`, `all`) |
| Joining | `Merge` node; implicit joins only by convention | Implicit: a container's end is the join |
| Failure | Per-node `onError`, `retryOnFail`/`maxTries`/`waitBetweenTries`; workflow-level `errorWorkflow` | `try` block (retries + `catch`), loop `on_error`; a failed step ends the run |
| Expressions | `{{ }}` in any parameter, JS in an isolated VM, data proxy (`$json`, `$node`, `$items`, …) | `{{path}}`, `{{= rhai }}`, `code` step; Rhai with hard caps |
| Authoring | Canvas + node parameter panel; AI builder writes SDK code; templates | Cards + graph view of the same tree; `teach_workflow` from a chat trace; editor test run |
| Triggers | Manual, schedule, webhook, form, chat, SSE, local file, error, sub-workflow, polling app triggers | Manual, schedule |
| Versioning | `versionId`, `activeVersionId`, `versionCounter`, history table | One draft, one published copy (ADR-9) |

The important difference is not the node count. It is that **n8n pays for a free graph with a
whole vocabulary**: items, run indexes, paired items, merge modes, execution order, and a canvas
whose validity cannot be decided by a walk. Oido's tree deletes that vocabulary at the cost of
`goto`-shaped flows, which it writes as `while`. Most of what follows is about taking n8n's *user
experience* without taking that vocabulary back.

---

## 2. What Oido already does as well or better

Do not rebuild these. They are listed so the recommendations later are not read as gaps.

- **Determinism is visible.** n8n has no first-class "this node calls a model" mark; Oido draws
  model steps dashed and names them in the editor. That is a stronger promise than n8n makes.
- **Bounded execution.** Every loop, script, sub-flow, branch count and run has a cap in one place
  (`MAX_STEPS` 50, depth 5, 100/1000 rounds, 10 000 step executions, 8 branches, flow depth 5,
  1 000 000 Rhai ops / 10 s). n8n's limits are per-workflow settings (`executionTimeout`) and a
  sandbox for expressions only; a runaway loop in n8n is bounded by the execution timeout, not by
  the definition.
- **Static validity.** `validate()` walks the tree and rejects a bad definition at save time: a
  missing tool, a circular `flow`, a `wait` inside `parallel`, an unknown bound name in a `code`
  script. n8n's builder validates connections and trigger presence
  (`ai-workflow-builder.ee/src/tools/validate-structure.tool.ts`) but cannot decide whether a graph
  terminates.
- **Taint.** Oido tracks outside text by name through `bind`, `set`, `code`, loops and `try`, and
  the guard sees it (`docs/guardrails.md`, ADR-4). n8n has no equivalent: an HTTP node's output is
  trusted everywhere downstream.
- **Secrets at the model boundary.** `guard::secrets::Hidden` replaces secrets with numbered
  placeholders before a model call and reveals them after. n8n's `redactionPolicy` is coarser and
  optional per workflow.
- **Pause that survives restart.** A `wait` with approval unwinds to frames and resumes from a
  saved cursor (`workflow/pause.rs`, `workflow_waits`). n8n's Wait node persists the execution too,
  but Oido's version re-validates the definition on resume and fails clearly if it changed.
- **Run log size.** A loop keeps first and last round in full and clips the rest. n8n stores full
  run data for each execution (subject to pruning settings); that is a real memory and database
  cost, and Oido's rule is the better trade-off for a desktop app.
- **Frames instead of sticky notes.** Oido's graph draws `if`/`switch`/`for_each`/`while`/`try`/
  `parallel`/`flow` as labelled frames. n8n 2.x added `nodeGroups` (`{id, name, nodeIds[]}`) with
  rules — no triggers, one connected subgraph, one entry and one exit, AI sub-nodes stay with their
  agent, one group per node — to support "extract to sub-workflow". Oido's frames are that idea with
  the structure already enforced. This is confirmation, not a gap.

---

## 3. Where the gap actually hurts, ranked

Each item says what n8n does, what Oido does today, what to take, and what it costs. The order is by
value per unit of change, not by how interesting it is.

### G1. Failure policy belongs on the step, not on a wrapper

**n8n.** Three levels, all per node:
- `onError: 'stopWorkflow' | 'continueRegularOutput' | 'continueErrorOutput'` — stop, carry on with
  the node's input passed through, or send the item down a separate error output.
- `retryOnFail`, `maxTries`, `waitBetweenTries` — retry the node itself.
- A workflow-level `errorWorkflow` plus an `ErrorTrigger` node for anything uncaught.

**Oido.** One block-level tool: `try` with `retries`, `backoff_ms` and `catch`, plus `on_error` on
loops and `parallel`. To let one flaky step continue you wrap it in a frame, which adds a nesting
level, changes the log paths, and moves the step's `bind` semantics (a `try` binds the body's last
value, not the step's).

**Take.** Optional fields on every step: `on_error: stop | continue`, `retries` (0–10),
`backoff_ms` (≤ 60 000). `continue` binds `null` and records the error in the log line. Keep `try`
as the block form for "several steps, one recovery path"; the per-step fields are the shorthand for
"this one call is allowed to fail".

Do **not** take `continueErrorOutput` as a third output. In a tree there is no second output to wire;
the tree-shaped equivalent is a `catch` list on the step itself, which is `try` with one step in the
body. If a per-step error path is wanted, make it `on_error: {catch: [steps]}`, not an output index.

**Cost.** Small: three optional fields, validation, engine branch, log line, editor toggles. It
touches the engine's single failure path, which is the one place to be careful.

**Invariant to keep.** A stop is never caught (already true for `try`); a retry never re-runs a step
that already had a side effect unless the author asked for it. n8n has the same hazard and documents
nothing about it; Oido's `try` doc already says the body may be re-run, which is honest.

### G2. Lists are second-class; n8n's item model is why

**n8n.** Every node receives a list and emits a list. Most nodes default to "run once per item", so
`Gmail → Filter → Set` needs no loop: the loop is the graph. `SplitInBatches` / `Loop Over Items`
exists only when batch size matters. `Code` exposes the choice explicitly (`runOnceForAllItems` vs
`runOnceForEachItem`).

**Oido.** A step yields one value. Lists exist as data (`for_each over`, `collect`, `parallel`
branches) but there is no "apply this to each element" shorthand, and no standard shape for a
tool that returns many things (a shell's `stdout` is text; a web fetch is a body).

**Take, in this order:**

1. **A stated rule for empty lists.** n8n's generation rules say "trust empty item lists — when a
   query returns 0 items, downstream nodes simply don't run". Oido needs the opposite stated
   explicitly because it has no items: an empty list is a value, the next step runs, and
   `for_each` over it runs zero rounds and binds `[]`. Write that in
   `docs/workflow-builder.md`; it is one sentence and it prevents a whole class of confusion when
   lists become common.
2. **`for_each` over a step result.** `over` is already evaluated as an expression over the scope,
   so `{{= files.stdout.split("\n") }}` works today; the gap is the editor, which offers earlier
   results by name but does not say which of their fields are lists. Use `found` to label a field
   "a list" in the picker, and add a one-click "loop over this field". No engine change.
3. **A "for each item" mode on `code`, not on every step.** n8n's Code node mode is the useful
   part of the item model. In Oido, `code` already sees the whole scope, so a `for` loop inside Rhai
   does the same job; the gap is discoverability, not capability. Ship a preset snippet
   ("run this for each item and collect the results") rather than a new mode.
4. **Shaping functions, not shaping nodes.** n8n has `Set`, `Filter`, `Sort`, `Limit`, `Aggregate`,
   `Summarize`, `RemoveDuplicates`, `SplitOut`, `Item Lists`. Oido has `set` and `code`. Do not add
   eight kinds. Verify what Rhai's standard library already gives (arrays have `filter`, `map`,
   `reduce`, `some`, `all`, `retain`, `truncate`, `dedup`, `contains`, `sort`), add only what is
   missing — realistically `parse_json` and `to_json` (tool results are text), and maybe
   `group_by`/`pluck` — and surface them as **named presets in the `set` step**: "Keep only
   matching", "Sort by field", "Take first N", "Turn text lines into a list", "Sum a field",
   "Group by a field". That is n8n's discoverability without n8n's node explosion.

**Cost.** (1) and (2) are documentation and picker work. (4) is a handful of Rhai functions plus
snippets, all under the existing `MAX_ARRAY` / `MAX_MAP` / operations caps.

**Invariant to keep.** A list is still one value with one `bind`. No per-item identity, no
`pairedItem`, no `runIndex`. If a future feature needs "which input produced this output", that is
the signal that the tree is being bent into a graph; solve it with `index` in the loop scope, which
already exists.

### G3. The expression loop has no feedback

This is the biggest day-to-day difference, and the cheapest to close.

**n8n.** An expression field is a small IDE: `{{ }}` highlighting, autocomplete of `$json.` fields
from the *real* upstream schema, a resolved-value preview under the field, a modal editor with the
function list, and drag-and-drop data mapping from the previous node's output panel. Extension
methods (`toUpperCase`, `toDateTime`, `isEmpty`, `average`, `sum`, …) are listed as you type.

**Oido.** `{{path}}` and `{{= rhai }}` work, conditions compile at save time, and the editor already
knows a step's real fields (`found`, from the Discover fields pass) and offers them by name. What is
missing is the loop: you cannot see what an expression resolves to before running, and you cannot
browse what is available.

**Take.**

1. **"Resolves to" preview.** Under an expression box, evaluate against the last known scope (the
   step's `found` schema, the previous run's bindings, or the test run's live scope) and show the
   value or the error. The evaluator is already bounded and already returns good messages with
   JavaScript-habit hints (`expr.rs::with_hint`); this is UI over an existing function.
2. **Path autocomplete from `found`.** The step picker already offers `result.field`; extend the
   same list into the text box as you type `{{`.
3. **A functions panel.** One list of what is available: Rhai's array/string/number/map methods,
   plus Oido's `trimmed()` and `matches(pattern)`. n8n generates its SDK reference *from the
   interpreter's own tables* so guidance cannot drift; Oido can do the same by rendering the panel
   from a single table that the checker also uses.

**Cost.** UI only, plus one table. No engine change, no new syntax.

**Invariant to keep.** `{{path}}` stays the easy case and stays unambiguous from `{{= expr }}`.
Do not add `$json`/`$node` aliases: in a tree there is one result per name, so the alias would be a
second spelling of `{{name}}` and a second thing to learn.

### G4. You cannot run to a step, or pin a result

**n8n.** Three features that together are its best editing experience:
- **Partial execution**: run to a chosen node (`destinationNode`), reusing `runData` for everything
  before it; `startNodes` to begin mid-graph.
- **Pin data** (`pinData: IPinData`): a node's output is fixed, so it does not run; the rest of the
  workflow runs against that data. Pin data is workflow data, not part of the definition.
- **Per-node test**: run one node against its real input and look at the output in the NDV panel.

**Oido.** One test run for the whole workflow, from the editor, unsaved, with an inputs box. It
works and it is honest about side effects, but a 12-step workflow with a slow model step at the top
must be re-run from the top to test step 11.

**Take.**
1. **Run to here.** In the card editor and the graph inspector: run the ancestor path of the
   selected step with the current inputs, stop after it, show its output in place. In a tree the
   ancestor path is well-defined (the list of enclosing frames and the position in each), which is
   exactly what `StepLog.path` already encodes.
2. **Pin a result.** "Use this result instead of running this step" — stored with the draft (not the
   definition, and never in the published copy), so the rest of the workflow can be iterated without
   repeating the expensive part. n8n stores it on the workflow; Oido should store it on the draft to
   keep `Definition` clean and to keep publishing honest.
3. **Run this step.** One step, with bindings taken from the last run or typed by hand.

**Cost.** Medium. (1) and (3) need an engine entry point that starts from a cursor with a supplied
scope — `workflow/pause.rs` already builds and consumes exactly that shape for resume, so the
machinery exists. (2) is a draft field plus an engine "use this value" branch.

**Invariant to keep.** A test run still says it runs for real, still goes through the guard, and
still saves nothing. A pinned value must be visibly marked everywhere it is used, or a stale pin
will be mistaken for a live result. n8n's pin marker in the canvas is the reference.

### G5. A workflow has no failure handler of its own

**n8n.** `settings.errorWorkflow` names another workflow; `ErrorTrigger` receives the failed
execution, the workflow and the error. It is global per workflow and can be `'DEFAULT'`.

**Oido.** A failed run is a failed run. `try` catches what the author remembered to wrap; the run
record has `failed_step` and `error`, and that is the end of it.

**Take.** An `on_failure` list at the root of `Definition` — a `catch` for the whole workflow, with
`error`, `failed_step` and the bound values in scope. It fits the tree (it is the outermost frame),
needs no registry, and is strictly more local than n8n's setting. The editor shows it under
"When it is done", next to `success`.

**Cost.** Small: one optional field, one engine path, one editor section. It reuses the `catch`
scope rule.

**Do not take.** A global "error workflow" registry. In a desktop app with one user, a root-level
catch is the same feature with fewer moving parts.

### G6. The authoring loop is the real thing to copy

n8n's AI builder is not interesting because it writes workflows. It is interesting because of the
loop around the writing, and Oido already has half of it (`teach_workflow`: trace → definition,
three attempts, the model is shown the problems and tries again, a still-wrong draft is reported,
not forced).

What n8n adds:

- **Plan Mode.** A planner agent writes a plain-language plan (summary, trigger, steps), the user
  approves or answers questions, and only then does the builder write anything
  (`prompts/agents/planner.prompt.ts`, `types/planning.ts`). The plan is deliberately non-technical:
  "what happens and why, not how it is implemented".
- **Language reference generated from the interpreter.** `prompts/sdk-reference/sdk-language.ts`
  renders the method list, grouping rules and inline constraints from the interpreter's own tables
  (`SDK_METHODS`, `FORBIDDEN_NODE_TYPES`, `BUILDER_BLOCKED_GLOBALS`, `SDK_INLINE_CONSTRAINTS`),
  "so guidance cannot drift from what the parser accepts".
- **Structured validation as a tool.** `validate_structure` checks connections and trigger presence
  and returns typed success/error responses, so the agent's repair step is mechanical.
- **Model-behaviour rules that are really bug fixes.** From `workflow-rules.ts`: never invent
  credential ids (use `newCredential('Name')`); trust empty item lists instead of synthesising fake
  items; wire both `ifElse` branches; omit a parameter rather than emit a placeholder; no positions
  (layout is computed).

**Take, in this order:**

1. **Generate the compile prompt's step reference from `editor::KINDS` and `definition`.** Today
   `workflow/compile.rs` carries a hand-written `SYSTEM` string describing the kinds and fields.
   That string and the code will drift. n8n's fix — render the reference from the same tables the
   validator uses — is directly applicable and removes a whole class of "the model wrote a field
   that no longer exists".
2. **A plan-before-draft path for "describe a workflow".** `teach_workflow` learns from what
   happened, which is the right default. For "make me a workflow that …", the n8n plan-then-approve
   shape matches `docs/llm-kick-in-planning-flow.md` and avoids generating 20 steps from a
   one-line request. The plan can be plain text in the chat; no new UI is required.
3. **Structured problems.** `Definition::validate` returns `Vec<String>`. Change the internal shape
   to `{path, code, message, hint}` and keep rendering the strings the UI shows. The repair loop
   then gets the failing path and a fix hint for free, and the editor can jump to the step. n8n's
   warning tracker and typed tool responses are the same idea.
4. **Port the four generation rules** as prompt lines with Oido's equivalents: every `bind` unique;
   a `tool` step's tool must exist and its args must match the schema; a `wait` may not sit inside
   `parallel`; a `switch` needs a `default` unless the cases are exhaustive; an empty list is a
   value, not a reason to invent one.

**Cost.** (1) and (4) are small. (2) is a prompt and a flow branch. (3) is a type change with a
mechanical adapter.

**Do not take.** The workflow-as-code SDK. Oido's definition is already JSON and the model writes it
directly with a validator in the loop; a second surface language would be a second thing to keep in
sync, which is the exact cost n8n pays with `@n8n/workflow-sdk` (interpreter, codegen, lint, mock
data, pin data, prompts, CLI).

### G7. Discoverability: search and notes

**n8n.** ~308 node families under `packages/nodes-base/nodes`. The reason that is usable is search:
`sublimeSearch` over `displayName` (weight 1.5), `name` (1.3), `codex.alias` (1.0), `description`
(0.7), plus connection-type scoring, deduped to the latest version. Plus `notes`/`notesInFlow` on
every node, and a Sticky Note node for canvas annotation.

**Oido.** A small, deliberate step set plus tools (shell, web, files, MCP, delegate, `flow`). The Add
step list is searchable; `discover.rs` and the tool picker already render a tool's schema as a form.
What is missing is the *description* layer: a tool's summary is the only thing to search, and a step
has no note.

**Take.**
1. **Search over tool names, summaries and aliases**, not just labels. MCP tools especially: a
   server's tool names are terse (`search_issues`), and an alias/description is what makes them
   findable. This is the Oido-native answer to 308 nodes.
2. **`notes` on a step** — one optional string, shown on the card and in the graph inspector. n8n
   users use notes constantly; it is the cheapest documentation feature in the product.
3. **Skip sticky notes.** Frames already carry the structure that sticky notes are used to fake.

**Cost.** (1) is a ranking function over data already loaded. (2) is one optional field, skipped by
the engine, plus a text box.

### G8. Run history: what is worth taking

**n8n.** An executions list (status, workflow, started, duration, mode), per-node run data keyed by
`runIndex`, retry, delete, "open in editor", and per-item JSON/binary/table views.

**Oido.** Runs page with nested step logs by `path`, first/last round in full, usage counts, pause
state. Gaps that matter: no per-step duration in the run view (the log has `ms`), no "copy this
output", no "run again from this step", no draft-vs-published diff.

**Take.** Show `ms` per step; a copy button on each output; "run again from here" reusing G4. Add a
read-only **compare draft to published** view — it needs no schema change, since both definitions
are already stored, and it is the question a person actually asks before publishing.

**Do not take.** Retrying a whole execution as a first-class object, or keeping every item of every
run. Oido's log is a deliberate size trade-off and should stay.

### G9. Triggers: keep the line where it is

n8n has manual, schedule, webhook, form, chat, SSE, local file, error, sub-workflow and polling app
triggers. Oido has manual and schedule, and `docs/workflow-builder.md` puts channel and webhook
triggers out of scope.

That decision is right for a desktop app and should not be relitigated here. Two notes for the
record:

- **The one n8n trigger with a real Oido analogue is `ExecuteWorkflowTrigger`** — a sub-workflow
  with declared inputs. Oido's `flow` step already does this, and the `inputs` map is the declared
  schema. Nothing to add.
- **Wait's webhook resume** (`Wait` node, `resume: 'webhook' | 'form'`) is the one place a local
  HTTP surface would buy something: an external event continuing a paused run. It is also a
  listening socket in a desktop app, with auth, port and lifetime questions. Do not add it without a
  concrete user request; approval and timers cover the local cases.

### G10. Credentials and redaction in logs

**n8n.** `credentials` per node, `ICredentialType` with `properties` and `authenticate`, encrypted at
rest, `credentialResolverId` and per-workflow `redactionPolicy`, plus `redaction` markers on
`INodeExecutionData` and `metadata.subExecution` for sub-workflow runs.

**Oido.** Secrets are handled at the model boundary (`guard::secrets::Hidden`): placeholders go to
the model, real values go to the tool. What is *not* handled is the run record: `StepLog.what` is
built from the step and `StepLog.output` is the clipped result, both stored in SQLite and shown in
the run view. A shell step whose command contains a secret, or a tool whose output echoes one, will
put it in the run log.

**Take (narrow).** Redact known secret values from `what` and `output` before a log line is stored,
using the same placeholder mechanism the guard already has. That is a correctness and safety fix,
not a feature, and it is the part of n8n's redaction that matters here.

**Do not take.** A credential type system. Oido's tools are shell, files, web and MCP; the secrets
they need are the ones the app already holds. A named-connection store with a "test" button is a
reasonable later feature, but it is a product decision (where do secrets live, how are they
rotated), not a workflow-model one, and it should not be smuggled in under "n8n parity".

### G11. Templates, presets and import/export

**n8n.** A template library, JSON import/export, and a "ready to run" starter workflow
(`features/workflows/readyToRun/workflows/aiWorkflow.ts` is a full graph shipped as data).

**Oido.** `workflow/examples.rs` is test fixtures, not a gallery, and `workflow/template.rs` is text
templating, not workflow templates. There is no import/export.

**Take.** Export/import first: the definition is already JSON, so it is a file dialog and a
`validate()` call. Then a gallery of 8–12 presets ("Summarize a folder", "Watch a site and write a
note", "Weekly repo digest", "Check a build and report"). Presets teach the step vocabulary better
than any document, and they go through the same `validate()` as a hand-built workflow. Keep them
read-only until saved.

**Cost.** Small for import/export, medium for the gallery (the definitions are the work, not the
code).

---

## 4. Node-by-node mapping

For anyone reading n8n workflows and asking "how would this be Oido".

| n8n | Oido | Note |
|---|---|---|
| Manual Trigger | Manual trigger | |
| Schedule Trigger / Cron | `trigger: schedule` | Already built (`docs/scheduler.md`) |
| Webhook / Form / Chat Trigger | — | Out of scope; deliberate |
| Execute Workflow (+ Trigger) | `flow` | Inputs are the sub-workflow's `inputs`; depth 5, no cycles |
| Error Trigger | `on_failure` (G5) | Proposed |
| If | `if` | Two branches, `cond` |
| Switch | `switch` | `cases`/`default`; `all: true` is "send to all matching outputs" |
| Merge | — | Implicit: a container's end is the join. `parallel` for concurrent branches |
| Split In Batches / Loop Over Items | `for_each` | Batch size has no equivalent; per-round side effects are the body |
| Wait (interval) | `wait: seconds` | ≤ 120 s sleeps in place, longer pauses |
| Wait (form / webhook resume) | `wait: approve` | Approval card; no HTTP surface |
| Set / Edit Fields | `set` | `values` are expressions; each sees the pre-step scope |
| Code (JS, both modes) | `code` (Rhai) | No I/O by design; same sandbox as expressions |
| Filter / Sort / Limit / Remove Duplicates / Aggregate / Summarize / Split Out / Item Lists | `set` + `code` + presets (G2) | Do not add kinds |
| No Op | — | A `set` with one value, or just omit the step |
| Stop And Error | a step that fails, or `code` raising | |
| HTTP Request | `tool` with `web` | Left out as a step kind on purpose |
| Read/Write Binary File, Spreadsheet, Convert to File | `tool` with `read_file`/`write_file`/`edit_file`/`shell` | Text and paths, not binary items |
| Execute Command / SSH | `tool` with `shell` | Guarded, tainted, logged |
| AI Agent + model/memory/tool sub-nodes | `generate`, `decide`, `delegate` | Sub-node wiring has no tree equivalent and is not needed |
| AI Transform | `generate` with `reply` fields | Structured output already exists |
| Sticky Note | — | Frames do the job |
| Node group ("extract to sub-workflow") | frames + `flow` | Structure already enforced |
| `notes` / `notesInFlow` | step `notes` (G7) | Proposed |
| `pinData` | draft-level pin (G4) | Proposed; not in `Definition` |
| `onError`, `retryOnFail` | step `on_error`, `retries` (G1) | Proposed |
| `executeOnce`, `alwaysOutputData` | — | Consequences of the item model; no tree equivalent needed |
| `$json`, `$node`, `$items`, `$binary`, `$input` | `{{name}}`, `{{name.path}}`, `{{= expr }}` | One result per name |
| `$now`, `$today`, `$execution`, `$workflow`, `$itemIndex`, `$runIndex`, `$position` | `code`/expressions; `index` in loops | Add nothing until asked |
| `$fromAI`, `$jmespath`, `$ifEmpty`, `$vars`, `$secrets`, `$env` | — | No equivalent, and none needed |
| Extension methods (`toDateTime`, `sum`, …) | Rhai methods + `trimmed()`, `matches()` | G3 functions panel |
| Expression preview / autocomplete | proposed (G3) | |
| Partial execution / per-node test | proposed (G4) | |
| Templates, import/export JSON | not yet | See G11 |

---

## 5. What not to copy, and the bill each one pays

| n8n feature | Why not | What it costs n8n |
|---|---|---|
| Free node graph | ADR-2. A tree always ends, joins are implicit, validity is a walk | `executionOrder v1`, `runIndex`, `pairedItem`, `Merge` modes, canvas validation that cannot decide termination |
| Items + `pairedItem` | Only needed because a graph can fan in and reorder | Every node author must think in arrays; expression lineage needs a memoised proxy |
| JS expressions in isolated-vm | ADR-3. Rhai is pure Rust, one syntax, caps per engine | A native dependency, a second runtime, a mirror of the extension functions in two places |
| ~308 node packages | Tool + MCP covers the same reach with a schema form | Each family is a package, a version, a credential type and a test surface |
| AI sub-node wiring (model/memory/tool/retriever) | `generate`/`decide`/`delegate` cover the useful part | Connection types beyond `main`, sub-node UI, a second graph inside every agent node |
| `$fromAI` and placeholder parameters | No equivalent needed; the tool schema is the contract | Model-authored parameter placeholders that must be resolved at run time |
| Webhook / form / chat triggers | Desktop app; a listening socket is a security surface | Auth, ports, lifetime, public URLs |
| Binary item data | Oido's tools are text and file paths | A second data channel through every node and every log |
| Global error-workflow registry | A root-level `on_failure` is the same feature, local | A setting, a lookup, a circular-reference problem |
| Workflow history table | One draft and one published (ADR-9) is enough; add a diff | Version rows, active-version pointers, retention |
| Keeping every run's items | Oido's first/last rule is the better desktop trade-off | Database growth and memory per execution |

---

## 6. Suggested order

Effort is relative to this codebase; risk is the chance of touching a promise in
`docs/workflow-builder.md`.

| # | Change | Value | Effort | Risk |
|---|---|---|---|---|
| 1 | Redact secrets from stored log lines (G10) | Safety | S | Low |
| 2 | State the empty-list rule in the workflow doc (G2.1) | Clarity | XS | None |
| 3 | Step `notes` (G7.2) | Authoring | S | None |
| 4 | "Resolves to" preview + path autocomplete (G3) | Authoring | M | Low |
| 5 | Run to here / run this step (G4.1, G4.3) | Authoring | M | Medium (engine entry point) |
| 6 | Per-step `on_error`, `retries`, `backoff_ms` (G1) | Reliability | S | Medium (failure path) |
| 7 | Root `on_failure` (G5) | Reliability | S | Low |
| 8 | Structured `validate` problems (G6.3) | Authoring + AI | S | Low |
| 9 | Compile prompt from `KINDS` (G6.1) | AI quality | S | Low |
| 10 | Shaping functions + `set` presets (G2.4) | Authoring | M | Low |
| 11 | Draft-level pin (G4.2) | Authoring | S | Low |
| 12 | Tool search over summaries/aliases (G7.1) | Discoverability | S | None |
| 13 | Preset gallery + export/import (G11) | Onboarding | M | Low |
| 14 | Plan-before-draft for "describe a workflow" (G6.2) | AI quality | M | Low |
| 15 | Draft-vs-published diff (G8) | Confidence | S | None |

Steps 1–4 are all small and independent; 5 and 6 are the two that touch the engine and deserve their
own tests. Nothing in this list changes `Definition` in a way that breaks stored workflows: every new
field is optional and defaulted, as ADR-1 requires.

---

## 7. Appendix: the two data models, side by side

### n8n

```ts
// packages/workflow/src/interfaces.ts
interface IWorkflowBase {
  id; name; active; isArchived; createdAt; updatedAt;
  nodes: INode[]; connections: IConnections;
  settings?: IWorkflowSettings; staticData?: IDataObject;
  pinData?: IPinData; versionId?; activeVersionId; versionCounter?;
  meta?; nodeGroups?: IWorkflowGroup[];
}

interface INode {
  id; name; type; typeVersion; position: [number, number];
  disabled?; notes?; notesInFlow?;
  retryOnFail?; maxTries?; waitBetweenTries?;
  alwaysOutputData?; executeOnce?;
  onError?: 'continueErrorOutput' | 'continueRegularOutput' | 'stopWorkflow';
  parameters; credentials?; webhookId?;
}

interface INodeExecutionData {
  json: IDataObject; binary?: IBinaryKeyData;
  pairedItem?: IPairedItemData | IPairedItemData[] | number;
  error?; metadata?: { subExecution }; evaluationData?; redaction?;
}
```

`IWorkflowSettings` is where a lot of behaviour hides: `timezone`, `errorWorkflow`, `callerPolicy`,
`saveDataErrorExecution`, `saveDataSuccessExecution`, `saveManualExecutions`, `saveExecutionProgress`,
`executionTimeout`, `executionOrder: 'v0' | 'v1'`, `engineType: 'v1' | 'v2'`, `binaryMode`,
`timeSavedPerExecution`, `availableInMCP`, `credentialResolverId`, `redactionPolicy`,
`redactCallerExecutions`, `customTelemetryTags`.

### Oido

```rust
// src/workflow/definition.rs
struct Definition {
  inputs: BTreeMap<String, Input>;
  steps: Vec<Step>;
  success: String;
  trigger: Trigger, // manual | schedule
}

struct Step {
  id; kind; bind?;
  // per-kind optional fields: tool, args, instruction, question, options, input,
  // cond, on, cases, default, all, over, as, steps, on_error, collect, max,
  // branches, retries, backoff_ms, catch, values, script, seconds, approve,
  // workflow, inputs, agent, task, reply, ...
}
```

The comparison that matters: n8n's node has **eight cross-cutting fields** (`disabled`, `notes`,
`retryOnFail`, `maxTries`, `waitBetweenTries`, `alwaysOutputData`, `executeOnce`, `onError`) that
apply to every node regardless of type. Oido's `Step` has exactly one (`bind`). G1 and G7 are the
argument that three of those eight — `notes`, `on_error`, `retries`/`backoff_ms` — are worth the
same treatment, and the other five are consequences of the item model and the canvas.
