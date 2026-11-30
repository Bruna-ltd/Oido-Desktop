# n8n's node panel: settings, parameters, and showing data

How n8n's node detail view (NDV) is put together, what its settings and parameter fields mean,
and how it turns a node's response into something a person can read. Then what of that belongs in
Oido's step window, and what does not.

Documentation only: nothing here is implemented by this document. Read `docs/workflow-builder.md`
first for what Oido's engine does today, and `docs/n8n-comparison.md` for the wider comparison;
this is the close-up on the panel, its settings, and the JSON/response side.

Status: 2026-11-30. n8n 2.49.0, source in `/home/djan/Projects/n8nClone/n8n`. Method: REA over
`packages/frontend/editor-ui/src/features/ndv` (120 files, 148,634 AST nodes, 0 parse failures)
plus source reading where the static graph truncates at its node ceilings; `packages/workflow`
for the semantics the panel displays. Evidence id at the end.

---

## 1. The two panels, side by side

Oido already has the same three-pane shape as the NDV. That matters: most of what follows is
about what each pane *says*, not about rearranging the window.

| | n8n NDV | Oido step window |
|---|---|---|
| Opens from | double-press a node on the canvas | double-press a step on the graph (`node_open`) |
| File | `features/ndv/shared/views/NodeDetailsView.vue` | `src/ui/workflow_node.rs` |
| Panes | Input, Parameters, Output | Input, Settings, Output |
| Resizable | yes, remembered per pane type | no; the dialog clamps, panes are fixed |
| Left pane | parent node's data, for mapping, or the data this node got | every name in scope, nearest first |
| Middle | tabs: action, credential, params, settings, community node, docs | one form, with Advanced tucked away |
| Right | the node's output, in six display modes | the step's output as a tree or as text |
| Below | — | Logs panel for the whole run (`src/ui/workflow_logs.rs`) |

The n8n window is `NodeDetailsView.vue`: `useNdvLayout` keeps a left/main/right split (default
40/20/40, minimum main width 368 px, minimum side 120 px, defaults 480 px for an inputless pane,
640 px wide, 420 px regular), persisted in local storage under a key per pane type. A trigger
node with no trigger panel gets the `inputless` layout instead of a left pane. Oido's window is a
dialog: width `(viewport + 360)`, clamped 820 to 1280, height `(viewport + 120)`, clamped 460 to
720; the two side panes are 300 px and the middle grows.

Oido's left pane is not a copy of n8n's. n8n has to ask "which parent node, and how far back?"
because a graph can have several. Oido walks the tree's scope and lists everything usable:
workflow inputs, the current item and its index, `error` inside a catch, and every earlier step's
result, reversed so the nearest is first (`Editor::available`). The same list is the mapping
surface: pressing a name writes it into the box with the caret, or the first box that takes names
(`App::map_into`). n8n makes you drag from the right pane or the left tree into a field.

---

## 2. Node settings: what the Settings tab actually holds

n8n separates a node's *parameters* (what the node does) from its *settings* (how the runtime
should treat it). The settings are defined in one place, `features/ndv/shared/ndv.utils.ts`, so
every node gets the same set.

`createCommonNodeSettings` produces:

| Setting | Control | Default | Meaning |
|---|---|---|---|
| `alwaysOutputData` | switch | `false` | emit an empty item instead of nothing when the node produced no items |
| `executeOnce` | switch | `false` | run once for the whole input, not once per item |
| `retryOnFail` | switch | `false` | enables the two below |
| `maxTries` | number, 2 to 5 | `3` | attempts in total |
| `waitBetweenTries` | number, 0 to 5000 ms | `1000` | delay between attempts |
| `onError` | select | `stopWorkflow` | `stopWorkflow`, `continueRegularOutput`, or `continueErrorOutput` |
| `notes` | text, 5 rows | `''` | a note for whoever reads the workflow |
| `notesInFlow` | switch | `false` | show the note on the canvas under the node |
| `customTelemetryTags` | fixed collection | `{}` | only when OTel span attributes are enabled |

`collectSettings` maps the node's own fields back into these names, and rewrites the legacy
`continueOnFail: true` to `onError: 'continueRegularOutput'`. `NodeSettingsHint` then puts small
badges on the node in the canvas for `disabled`, `alwaysOutputData`, `executeOnce`, `retryOnFail`
and a non-stopping `onError`, so a node whose failure is being swallowed does not look identical
to one that will stop the run.

The important design point is not the list; it is that these are *runtime policy*, kept apart
from the node's own parameters, and that the panel repeats them on the canvas as hints.

### What Oido has

Per-step policy is already on the step, not in a wrapper: `notes` is on every step, and `on_error`,
`retries` and `backoff_ms` (`Step` in `src/workflow/definition.rs`, shown under **Advanced** in the
card) are accepted by `tool`, `generate`, `decide` and `code`. `try` takes `retries` and
`backoff_ms`; `for_each` and `parallel` take `on_error` for their rounds or branches. Limits are
`MAX_RETRIES` and `MAX_BACKOFF_MS`, checked by `validate`.

| n8n setting | Oido | Verdict |
|---|---|---|
| `retryOnFail` + tries + wait | `retries` + `backoff_ms` on the step | same idea, one fewer switch |
| `onError: stopWorkflow` | the default (no `on_error`) | same |
| `onError: continueRegularOutput` | `on_error: continue` | same |
| `onError: continueErrorOutput` | `try` with a `catch` | different shape, same reach |
| `notes`, `notesInFlow` | `notes` exists; not shown on the card | half |
| `executeOnce` | none, and not needed | explicit loops already say "once" |
| `alwaysOutputData` | none, and not needed | a step binds `null` when it made nothing |
| `disabled` | none, and not needed | a disabled step in a tree is a step you remove |

`executeOnce` and `alwaysOutputData` exist because n8n pushes item arrays through a graph: a node
that fans out must be able to say "collapse to one call" or "invent an empty item so the next
node still runs". A tree step has one value and the next step runs regardless; removing the step
or not looping it is the direct expression of both. Copying them would add two switches that
change nothing.

`continueErrorOutput` routes an error to a second output that downstream nodes can read. A tree
has no second output; `try` is the structured form of the same intent, and it is better because
the recovery is a block you can read rather than a wire you have to follow.

---

## 3. Parameters: the field model

The middle pane is `ParameterInputList.vue`, which is a renderer for a declarative field list.
Each entry is an `INodeProperties`: `displayName`, `name`, `type`, `default`, `description`,
`hint`, `options`, `displayOptions`, `disabledOptions`, `required`, `typeOptions`,
`noDataExpression`, `credentialTypes`, `modes`, `routing`, `validateType`, `extractValue`.

### 3.1 Showing and hiding fields

`displayParameter` in `packages/workflow/src/node-helpers.ts` decides whether a field is drawn:

- `show`: **all** listed rules must match. Each rule compares the named field's value against the
  allowed list. If a value is an expression (a string starting with `=`), the rule answers "show"
  because the real value is not known yet.
- `hide`: **any** matching rule hides the field.
- `disabledOptions` uses the same matcher to render a field read-only instead of absent.

`ParameterInputList` re-runs this whenever the node or its values change (throttled 200 ms), and
when a field stops displaying it emits `value: undefined` for it, so a hidden field does not leave
a stale value behind. `removeMismatchedOptionValues` does the same for an option that is no longer
in the list. This is a small rule with a large effect: the set of visible fields *is* the node's
state machine, and hidden state is cleaned rather than remembered.

Oido's fields are chosen per kind (`specs` / `fields_for_kind` in `src/workflow/editor.rs`) and do
not depend on the values of other fields; the only value-driven form is the `if`/`switch` condition
builder, which swaps parts for an expression, plus the `Advanced` toggle. That is a real
difference, but a small one in practice: Oido has no node with twenty resource-and-operation
permutations, because a tool's shape comes from its schema. The cost is that a kind with a
genuinely value-dependent field cannot express it; the benefit is that the form cannot be in a
state the definition rejects.

### 3.2 Which field types exist

`ParameterInput.vue` dispatches on `parameter.type`; `ParameterInputList` handles the types that
contain other fields.

| Type | Control |
|---|---|
| `string` | text box, with expression mode |
| `number` | numeric box, with expression mode |
| `boolean` | switch |
| `options` | select; option `description` shown under the name |
| `multiOptions` | multi-select |
| `color` | colour picker |
| `dateTime` | date/time picker |
| `json` | JSON editor (CodeMirror), secret-aware |
| `code` | JS, Python, SQL, HTML or CSS editor in a modal |
| `credentialsSelect` | credential picker |
| `resourceLocator` | a value plus a mode: pick from a list, type an id, or type a URL |
| `workflowSelector`, `agentSelector` | entity pickers |
| `icon`, `curlImport`, `button` | special controls |
| `notice`, `callout` | text, section header, or dismissible callout |
| `collection` | optional named group, each member toggleable |
| `fixedCollection` | repeated group (a list of entries) |
| `resourceMapper` | map a remote resource's fields into this node's parameters |
| `filter` | condition builder (field, operator, value), and/or groups |
| `assignmentCollection` | list of name/value assignments, with a type per row |

The structured ones are the interesting ones because they are not scalars: they are how n8n
expresses "set these fields", "only continue when these conditions hold", and "map these
columns". Oido already has the middle of that: a condition builder for `if`/`while`
(`comparison`, with `expression_toggle` to fall back to a raw expression), and `code`/`set` for
assignments. It has no field-mapping table, and no resource locator, because its tool parameters
are filled from a schema rather than mapped from a remote object.

A detail worth copying: `ResourceLocator` is one control with three modes (`list`, `id`, `url`),
each mode able to carry its own placeholder, hint, URL template and regex validation. Oido's
pickers (agent, tool, workflow, model) already have the "choose one or type one" shape but not a
mode switcher; they do not need one until a value can legitimately be addressed three ways.

### 3.3 Fixed or expression, per field

Every scalar field has two modes, switched by a small toggle beside the input: **fixed** (a
literal) and **expression** (a value computed at run time). The model is simple and explicit:

- an expression is a string beginning with `=`;
- switching to expression wraps the current literal, so nothing is lost;
- switching back parses `=1` to the number 1 and `=true` to the boolean, falling back to a string;
- a resource-locator value carries `__rl: true` so its wrapper is recognised on the way back.

`ParameterInputWrapper` resolves the expression against the execution data and shows the result
under the field. `ExpressionParameterInput` resolves through the same data proxy (`$json`,
`$node`, `$input`, `$now`, `$vars`, …) and opens a popover with the resolved value or the error;
the full-screen editor (`ExpressionEditModal`) does the same with segment highlighting, so a
broken segment is pointed at, not just reported. That editor resolves against the last successful
execution, so a value appears only when there is one to resolve against.

Oido's `expression_toggle` is the same idea: `{{path}}` for text with holes, `{{= expr }}` for a
bare Rhai expression, and `preview_line` under a focused box that says `Gives: …` or `Cannot work
it out yet: …` from the last try's memos. The one thing n8n does that Oido does not is show the
preview *inside* the expression editor with per-segment errors; Oido shows one line under the
field.

### 3.4 Issues on a field

n8n computes issues with `NodeHelpers.getParameterIssues` (required, type and schema validation,
resource-locator regex and mode rules) and `getNodeParametersIssues` (the node's own plus
credential and input issues). `getNodeParametersIssues` returns `null` for a disabled or pinned
node, so a parked node does not shout. The panel draws a red triangle beside the field and lists
the messages in a tooltip (`ParameterIssues.vue`); credential and input issues are separate lists
and the node shows a count.

Oido validates a whole definition at save time (`validate`), and the editor keeps the result in
`Editor::problems`, a flat list of strings like `2.then.0: retries is 0 to 10`, shown at the
bottom of the inspector and again when a run is refused. That is the right authority and the
right moment, but not the right place: a person editing the tenth box of a step does not see the
problem next to it. The string already carries the path; mapping it back to a `Loc` and a field is
mechanical.

---

## 4. Showing a response: the part worth studying

This is where n8n has spent the most effort, and where the difference is easiest to feel. Take
one node that returned three items:

```json
[
  { "id": 1, "user": { "name": "Ada" },   "tags": ["a", "b"] },
  { "id": 2, "user": { "name": "Grace" }, "tags": [] },
  { "id": 3, "user": { "name": "Linus" } }
]
```

n8n can show that same data in six display modes; Oido shows one.

### 4.1 The panel's two axes

`RunData.vue` (2,789 lines) sits in both the input and output pane and has two independent
choices:

- **pane mode**: the left pane is `mapping` (the parent node's schema, to drag from) or
  `debugging` (the data this node actually received); the right pane is `regular` or `logs` (for
  AI nodes).
- **display mode**: `schema`, `table`, `json`, `binary`, `html`, `ai`. Defaults are per pane:
  input opens on `schema`, output on `table`.

A node with nothing feeding it has no input pane; an AI node can show its model interaction log
instead of its return value. Everything else is a function of the run data.

### 4.2 Schema view

`VirtualSchema.vue` + `useDataSchema` build one schema for *all* items: `getSchemaForExecutionData`
merges the items (`merge({}, head, …tail, head)`) and `getSchema` walks the result. So:

- the keys are the union across items;
- a scalar's displayed value is the first item's, because the head is merged last;
- an array can be collapsed to its first entry with the keys of all entries merged, or expanded
  item by item;
- each node knows its JSON path, its type, and its value, and binary values carry their metadata.

Rows are virtualised and nested, and each group can be collapsed. The pane has its own search box
(`RunDataSearch`) that filters which items are shown. Rows are draggable into a field, and
the dropped value becomes an expression. The copy actions — **copy value**, **copy item path**,
**copy parameter path** — live in the JSON view (`RunDataJsonActions.vue`); the last two build
`$item(0).$node["Node name"].json.user.name` and wrap it in `{{ … }}`. This is the view that makes
"show me the shape" cheap: no scrolling through brackets, and a path is never more than a drag or
a menu away.

### 4.3 Table view

`RunDataTable.vue` builds columns as the union of keys across items, in encounter order, and rows
as one line per item; a missing key is an empty cell, and a nested object is shown as a chip that
opens as JSON. Columns can be collapsed, and both ends are capped: "all items" stops at
`MAX_DISPLAY_ITEMS_AUTO_ALL` (250) so a 10,000-item response does not lock the tab, and columns
stop at 40 (`MAX_COLUMNS_LIMIT`) with a notice when there are more. This is the view that answers
"what do the rows have in common", and it is the one Oido misses most: a list of objects as a tree
is fifty branches, each saying "3 fields".

### 4.4 JSON view

`RunDataJson.vue` wraps `vue-json-pretty` with `deep: 10` and `show-length`, so depth is bounded
but visible; a long array says how long it is instead of rendering it. Selecting a node exposes
the same copy actions, and the whole document can be downloaded with `downloadJsonData` →
`saveAs`. This is the escape hatch for shapes the other views flatten badly: a deeply nested
object, a map with 200 keys, a value that is a string of JSON.

### 4.5 What surrounds the data

The panel is not just a viewer. Around the display modes:

| Affordance | Behaviour |
|---|---|
| Pagination | `RUN_DATA_DEFAULT_PAGE_SIZE` 25 per page, with a page offset; large arrays are paged rather than truncated |
| Run selector | a node that ran several times (loops, multiple items) has a dropdown labelled `1 of 3 (42 items)`, with a sub-execution count appended when the node started any |
| Branch tabs | one tab per output, named from `outputs[].displayName`, so an IF or Switch says which branch you are looking at |
| Size gate | above 1 MB of data (4 MB schema, 512 KB logs) the pane stops rendering the data and says so instead of freezing |
| Download | the current node's data as a `.json` file |
| Pin / edit | output can be edited in place and pinned, so a downstream node can be built without re-running; pin data is stored in the workflow (`pinData`) and overrides run data |
| Errors | `NodeErrorView.vue`: message, description, HTTP code, and `context`/`extra`/`cause` with circular references replaced; copy details |
| Empty states | not run, waiting, no output, redacted, binary only — each says which |
| Staleness | `useNodeDirtiness` compares the node's parameter/connection history with the run's timestamp and marks output `PARAMETERS_UPDATED` or `UPSTREAM_DIRTY`, offering a re-run |
| Redaction | in an execution view, values are replaced per policy; a "fake content" mode fills shapes so the layout still reads |
| AI-simulated guard | data produced by a simulated AI step is labelled as such and kept out of expressions until it is real |
| Hints | `getGenericHints` adds notes such as "this node did not run", gated by `location` and `whenToDisplay` |

The data itself arrives by push, not by polling: `executionStarted`, `nodeExecuteAfter`,
`nodeExecuteAfterData`, `executionFinished`. `IRunData` is `node name → ITaskData[]`, one entry
per run of that node; each `ITaskData` has `startTime`, `executionTime`, `executionIndex`,
`source`, `hints`, `data` (`main → output → items`), `error`, and metadata. A node's issues and
pin data are also keyed by node, which is why the panel can show a stale or failed node's last
known output without a re-run.

### 4.6 What Oido shows today

The step window's right pane (`workflow_node.rs::output_pane`) and the Logs panel
(`workflow_logs.rs`) are the two readers.

- **Output pane**: `App::made_by` finds the step's last log line and whatever result was kept, and
  returns a `Made { value, error, running, note }`. An object or array becomes a `flow_node::rows`
  tree; a scalar becomes monospace text clipped at 4,000 characters; a failure is the error string
  in warning colour; "Not run yet. Execute this step…" and "Nothing came back." are the empty
  states; the note is `round 2 · 143 ms`.
- **Input pane**: `Editor::available` plus `flow_node::rows` over each prior result. Fields the
  step has not seen yet come from `found` (the model-written field list, `discover.rs`), so the
  tree has names before the first run.
- **Tree**: `flow_node::rows` is a pure function over `serde_json::Value` (or `Field`s), with one
  level open by default, 50 entries per list (`SHOWN`) and a `… N more` row after them, and 60
  characters per preview (`PREVIEW`). Branches remember being turned over in `wf_graph.flipped`,
  so the tree survives a redraw.
- **Logs**: every line in run order, indented by nesting, with a status icon, what it did, its
  round and its time; selecting a row selects the step on the graph; the detail shows the error or
  the output, clipped at 4,000 characters (`OUTPUT_MAX`). This is broader than the NDV's right
  pane: it is the whole run, not one node.

So the shapes map like this:

| Question | n8n | Oido |
|---|---|---|
| What keys does it have? | schema view, merged across items | tree, first level open |
| What do the rows look like? | table view, union of columns | one tree row per item |
| What is the raw value? | JSON view, depth 10 | monospace text, clipped |
| How do I find a key? | search/filter in schema and table | scroll |
| How do I use a value? | drag, or copy path/expression | press the row |
| What did it receive? | input pane, debugging mode | input pane, every prior result |
| Which run is this? | run selector | the log line's round |
| Is this still true? | stale badge + re-run | not said |
| Can I keep it? | pin/edit | no |

---

## 5. Where Oido is already the better shape

Worth stating before the gap list, because three of these are things the NDV cannot do:

- **The left pane is the mapping surface.** Pressing a name is one keystroke and works without a
  mouse, and the same tree serves "what can I use" and "what did it make". n8n needs a drag, a
  target, and a separate copy-path menu.
- **One renderer, one value.** `flow_node::rows` is pure and tested; there is no reactive proxy,
  no `runIndex`, no `pairedItem`, no branch tabs, because a step has one result. The NDV's 2,789-line
  `RunData.vue` is the price of the item model, not of the display.
- **Freshness is computed, not tracked.** `StepMemos::before` keeps each memo with the step as it
  was, and takes memos only while `was == now` (and only for the same inputs). n8n instead walks
  the undo stack and the connection maps to decide dirtiness. Oido's answer is already correct at
  run time; it is only not shown.
- **Policy sits on the step.** `on_error`, `retries`, `backoff_ms` and `notes` are fields of the
  step, so there is no settings-versus-parameters split to explain and no second place to look.

---

## 6. Gaps, ranked

These are additional to `docs/n8n-comparison.md`'s G1–G11; G4 (run to a step, pin a result)
already covers the pin/edit half of the NDV and is not repeated here. IDs are P1–P8 so they do
not collide.

### P1. The window never says its data is old

`preview()` and `result_of()` read the last try's memos, and editing a step does not clear them.
So after changing a box, the Output pane can still show the old result and the Input tree can
still offer old field names, with nothing saying so. The engine already knows the answer:
`StepMemos` stores each memo beside the `Step` it came from, and `before()` compares them
structurally. Exposing "the step changed since this ran" (and the same for inputs) is a small,
honest addition: one predicate on `StepMemos`, one line in the pane, one **Run again** button.
This is the cheapest real fix in the list.

### P2. One shape for every list: the tree

A list of objects is the common shape, and a tree renders it as N branches each saying "3 fields".
n8n's table view — union of keys, one row per item — is the view that answers "what do the rows
have in common". The right Oido version is not n8n's table component: it is a second projection of
`Row` (the paths are already there), with columns derived from the union of keys and a cap like
`SHOWN`. It belongs beside the tree in the output pane, and in the logs detail for a step that
returned a list. This is the largest readability win in the list, and the one with a real design
decision: which fields become columns when the objects disagree.

### P3. No search, and a cap you cannot get past

`SHOWN` is 50 and `PREVIEW` is 60. The list cap is announced — a longer list gets a `… 312 more`
row — but that row cannot be pressed, so the 51st item onward is unreachable from the tree; and a
200-key object cannot be filtered at all. n8n's pane has search over the items, its schema view
flattens, and its table caps rows and columns with a notice. The cheap fix is a pressable "show
more" (or a larger cap once the user asks for it) plus a filter box over `Row.label` and
`Row.path`. No virtualisation is needed at Oido's limits.

### P4. A path can be inserted, but not copied

`map_into` writes the path into the focused box, which is the common case. Missing are the two
neighbouring actions n8n offers: copy the value, and copy the path *as text* without touching the
focused box — useful when the target is a `code` script or a message to someone else. `path_text`
already knows the bracket form (`items[0].name` in an expression, `items.0.name` in plain text),
so this is a row action, not new path logic.

### P5. Problems are listed at the bottom, not beside the field

`Editor::problems` is a flat `Vec<String>` produced by `validate()` on save, rendered in `tail`.
The strings already begin with the step path (`2.then.0: …`), so the information to attach a
problem to a `Loc` and a field is present; only the shape is wrong. A structured problem
(location, field, message) rendered under the box would match n8n's field-level triangle without
changing when validation runs. It also makes the run-refusal notice able to point at the step.

### P6. An error is one string

`StepLog.error` is a `String`; the pane shows it in monospace. n8n's `NodeErrorView` separates
message, description, HTTP code, and structured context. Oido's failures are its own —
Rhai, a tool, a model, a shell command — so a stack is not the useful part, but "which step, which
tool, which argument, and the underlying message" is. This is a formatting change in the engine
plus a small block in the pane; it should stop short of inventing a stack that does not exist.

### P7. Field types are schema-wide, not value-aware

A tool parameter typed `string` with `format: date-time` gets a text box; a parameter that is a
long code string gets a one-line box unless the schema says JSON. Oido's `ArgKind` has five values
(`Text`, `Whole`, `Number`, `Flag`, `Json`) plus choice lists. The useful additions are narrow: a
multi-line box for a schema `string` with a high `maxLength` or a `format: date-time` hint, and a
"secret" treatment for a schema marked as such. The full n8n type zoo is not the goal; the schema
is the contract, and it should be read more carefully rather than replaced by twenty controls.

### P8. Policy badges are missing from the card

A step with `on_error: continue` or `retries: 3` looks exactly like one without. n8n puts badges
on the node precisely because a swallowed failure is easy to miss. Oido's card already carries
kind, id and bind; a one-word badge (`continues on error`, `3 tries`) is a small, high-value hint,
and it is the canvas half of the settings tab.

Two more that are deliberately not ranked:

- **A raw JSON mode with a size gate.** P2 and P3 cover the readability; a raw toggle is only
  needed for pathological shapes, and the logs' 4,000-character clip already bounds the damage.
  Add it if P2's columns turn out to be the wrong projection, not before.
- **Pin/edit output as test data.** Real, useful, and already G4. It is the one feature in this
  document that changes the run model rather than the panel, so it should be designed there.

---

## 7. What not to copy

| NDV feature | Why not | What it costs n8n |
|---|---|---|
| Tabs for action / credential / params / settings / docs / community node | Oido has one form and an Advanced section; the split exists because a node package can have many parameter groups and a docs page | one tab component, per-tab parameter splitting, auto-select rules |
| AI sub-connection lists (model, memory, tool, retriever) | `delegate` and the agent row cover the useful part; sub-connections are a second graph inside a node | connection types beyond `main`, sub-node UI, per-node wiring state |
| Resource mapper | It maps a remote resource's schema to a node's fields; Oido's tool schema already is the field list | a schema fetch, a mapping table, stale-schema refresh |
| `$fromAI` and placeholder parameters | The tool schema is the contract; a model fills arguments, not placeholders | a second resolution pass and a UI to edit the placeholders |
| Item arrays, `runIndex`, `pairedItem` | ADR-2: a tree step has one value, and joins are implicit | arrays everywhere, branch tabs, lineage proxies |
| Per-node run selector and sub-execution counts | A step runs once per visit; the log line's round already says which visit | a run index per node, a selector, a second pagination |
| 1 MB / 4 MB / 512 KB hard gates with download-only fallback | Oido's limits are 4,000-character clips and 50 tree rows; a bigger gate is a symptom of storing full run data | full run data, a size check on every render, a download path |
| Redaction policies per execution | Oido redacts at the store (`RunRecord::redacted`), before anything is kept | per-view policy, fake-content modes, redaction tests per display mode |
| Drag-and-drop mapping | Pressing a name is faster and keyboard-complete | draggable targets, drop zones, a drag state machine |

---

## 8. Suggested order

| # | Change | Why first | Size |
|---|---|---|---|
| 1 | P1 stale marker + re-run | The window is currently silently wrong after an edit; the engine already knows | small |
| 2 | P5 problems beside the field | Validation already has the path; only the shape changes | small |
| 3 | P8 policy badges on the card | One word per step; catches swallowed failures | small |
| 4 | P3 reachable tail + filter | Removes an unreachable tail and the inability to find a key | small–medium |
| 5 | P2 table projection of `Row` | The biggest readability gain; needs a column-union decision | medium |
| 6 | P4 copy value / copy path | Rounds out the mapping surface | small |
| 7 | P6 error shape | Useful, but only after the panel says what failed where | medium |
| 8 | P7 schema-aware controls | Improves tool forms without changing the model | medium |

Items 1, 2, 3 and 6 are independent and do not touch the definition format. Item 5 is the only
one that needs a design decision (which fields are columns when items disagree); item 7 is the
only one that changes what the engine reports.

---

## 9. Appendix

### Constants

| n8n | Value | Where |
|---|---|---|
| Data pane page size | 25 | `app/constants/nodes.ts` (`RUN_DATA_DEFAULT_PAGE_SIZE`) |
| Data / schema / logs size gate | 1 MB / 4 MB / 512 KB | `app/constants/limits.ts` |
| Table "all items" cap | 250 | `app/constants/limits.ts` (`MAX_DISPLAY_ITEMS_AUTO_ALL`) |
| Table column cap | 40 | `RunDataTable.vue` (`MAX_COLUMNS_LIMIT`) |
| Preview executions kept in memory | 10 | `app/constants/limits.ts` (`MAX_PREVIEW_EXECUTIONS_IN_MEMORY`) |
| JSON view depth | 10 | `RunDataJson.vue` |
| NDV min main / side width | 368 / 120 px | `panel/composables/useNdvLayout.ts` |
| NDV default main width | 480 (inputless), 640 (wide), 420 (regular) | same |

| Oido | Value | Where |
|---|---|---|
| Step limit | 50 | `src/workflow/definition.rs` (`MAX_STEPS`) |
| Log output kept | 4,000 chars; 200 after 5 rounds | `src/workflow/engine.rs` (`KEEP`, `KEEP_IN_A_LONG_LOOP`) |
| Logs detail clip | 4,000 chars | `src/ui/workflow_logs.rs` (`OUTPUT_MAX`) |
| Tree list cap / preview | 50 rows / 60 chars | `src/flow_node.rs` (`SHOWN`, `PREVIEW`) |
| Node window size | 820–1280 × 460–720 | `src/ui/workflow_node.rs` |
| Discover sample / fields | 6,000 chars / 40 | `src/workflow/discover.rs` |

### The two run-data shapes

n8n:

```
IRunData            = { [nodeName]: ITaskData[] }
ITaskData           = { startTime, executionTime, executionIndex, source,
                        hints?, data?: { main: Array<INodeExecutionData[] | null> },
                        error?, metadata? }
INodeExecutionData  = { json: IDataObject, binary?, pairedItem? }
```

Oido:

```
StepLog = { id, kind, what, output, error?, ms, path, rounds, running }
Outcome = { ending, output, steps: StepLog[], usage, snapshot?, memos }
Memo    = { logs, bound: Option<(name, Value)>, tainted: Vec<(name, why)> }
```

The difference is the whole comparison in two lines: n8n's unit is an item in a named output of a
node in a graph; Oido's is a step in a tree with one value and a path.

### Evidence

REA analysis of `features/ndv`: 120 files, 148,634 AST nodes, 2,711 findings, 0 parse failures.
Retained evidence `ev_bbfe7039883c3d76bf9a071de24811f63ba433739f08e99c31ef432ef9287245`;
the summary view `ev_4254abb6b9c5c45108ee458b65593ddf6e6cf9738d1e9c8853f67297574fd25d` is not a
valid `inspect_analysis_view` target. Findings are static and truncated by node ceilings; the
claims above were checked against the source files named in each section.
