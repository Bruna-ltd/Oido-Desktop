# System One servers

TypeSafe's System One models answer typed questions (yes/no, one of some options, a score, where
something is) instead of chatting. Cloudflare's `clef` answers the same kinds of question, and
`clairic` pulls typed fields out of text, images and PDFs. This lets a person connect their own
server that runs them, for example `https://ai.bruna-tech.com/e/oido-desktop/v1/run`.

Status: agreed 2026-11-28. P1 and P2 built on `feat/system-one-servers`; checked by hand against a live server (`/models`, a clef question, a clairic-flash extraction).

## Before

- `typesafe::BASE` (`https://api.typesafe.ai/v1`) was hardcoded at every call: agent tools,
  delegated workers, flow steps, skill offers, the bulk check.
- Your own servers (`llama-server:*`) could only be chat servers (`Wire::Server`).
- Nothing pulled fields out of text.

## Wire

| | TypeSafe | clef / clairic server |
|---|---|---|
| Request | `POST {base}/systemone` | `POST {url}`, the URL as given (`…/v1/run`) |
| `model` | `jev-latest` | `clef` for questions, `clairic` for fields |
| Images | `assets` map, refs in `state`, `TypeSafe-Danger-Zone-Images` header | `images: ["data:image/png;base64,…"]`, at most 4, 4 MiB each |
| Questions | `noul`, `choice`, `score` (1–10 levels), `box` | `noul`, `choice`, `score` (2–10 levels) |
| Reply | `{answers: {q: {type, noul\|choice\|score…}}}` | same for clef; a reply wrapped as `{result: …}` (Cloudflare's own API) is unwrapped |

Payloads: <https://developers.cloudflare.com/workers-ai/models/clef/>,
<https://developers.cloudflare.com/workers-ai/models/clairic/>.

## Decisions

**ADR-1: a server has a kind, Chat or System One.** The Add server form keeps name, URL and key,
and gains the kind. A System One server lists no chat models (`serves_chat` is false for it), like
TypeSafe. Rejected: a single built-in "Cloudflare" slot, which can't point at your own proxy.

**ADR-2: one backend value replaces the hardcoded base.** `typesafe::Backend { wire, url, key }`
is what every call takes; `systemone()` changes only the path, how images go and the header by
wire. Request building and answer reading stay shared. Rejected: a copy of `typesafe.rs` for
clef, since the answers have the same shape.

**ADR-3: your server comes first.** While a System One server is connected it answers yes/no,
choose and score. TypeSafe is used when there's no such server. `typesafe_locate` always goes
to TypeSafe, since clef has no `box`, and it is offered only while TypeSafe is connected.

**ADR-5: what a server runs decides its tools.** Connecting reads `{url}/models`; each entry
with `family` `questions` or `fields` (or, without one, an id starting `clef` or `clairic`) is
saved with its job as its name, in the usual models table, never listed for chat. A server with
no list is posted one tiny clef question and one tiny clairic field instead. A `questions` model
means the question tools, a `fields` model `extract_fields`, and calls send that model's id (e.g.
`clairic-flash`). Until it is known what a server runs, it is checked again when a model or tool
picker opens, or with "Check again" on its row.

**ADR-4: one `extract_fields` tool (P2).** Its arguments are `content`, optional `images` and
`documents`, and `fields`, sent to clairic nearly as given; the server's refusal text goes back
to the agent. Rejected: a tool per field type (13 types, too much schema in every prompt).

## Phases

- **P1:** the server kind, `Backend`, and the question tools sent to the clef server; tests on a
  fake server.
- **P2:** `extract_fields`, and as a flow step. Done: the answer keeps `value`, `confidence`,
  `guess`, `median`, `p10`, `p90`, `failure_reason` per field, and a note when `truncated`.
- **P3:** PDF `documents`, `clef-flash`, a cost hint (each clairic `text` field is its own pass,
  billed with the whole state and images again).

## Risks

- The proxy's shape is assumed from Cloudflare's docs; it needs one live check with a key.
- clef refuses images over 4 MiB or 16 megapixels; `fit()` already shrinks to 1568 px sides.
- A one-level score is fine for TypeSafe and refused by clef.
