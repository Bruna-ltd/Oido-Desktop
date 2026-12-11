# Toasts

Toasts are short notices that pop up inside the Oido window: "Saved", "Could not reach
TypeSafe", "Workflow finished". They are for the window you are looking at. A reply that finishes
while the window is out of sight still goes through the desktop's own notifications
(`src/notify.rs`); toasts do not replace those.

## How a toast looks and behaves

- They stack at the bottom right, newest at the bottom, at most **3** on screen. More wait in
  line, and the next shows when one closes.
- Each has a **kind**: info, success, warning or error, with its own icon and colour.
- Each has a title, an optional line under it, an optional row of **action buttons** and a
  **close** button (×).
- **Esc** closes the newest one when nothing else takes Esc (an open dialog takes it first, and a
  focused text field uses it to let go of focus).

## How long one stays

| Kind | Stays |
|---|---|
| info | 4 s |
| success | 4 s |
| warning | until closed |
| error | until closed |

A toast with action buttons stays 6 s instead of 4, so there is time to press one. A caller can
set any duration, or make any toast stay until closed.

The time only runs while the toast is on screen and you can see it:

- not while it waits in line (its time starts when it shows),
- not while the pointer is over it (it starts again from where it was when the pointer leaves),
- not while the Oido window is out of focus (another window is in front, or it is minimized or
  hidden in the tray).

A thin bar along the toast's bottom edge shows the time left. A toast that stays has none.

## Keys: updating a toast in place

A toast may have a **key**. Showing a toast whose key is already on screen (or waiting) replaces
that one where it is and starts its time again, instead of adding another. That keeps a repeated
"Saved" to one toast, and it is how progress shows: a "Saving…" that stays, then "Saved" under
the same key, which hides after its 4 s. A toast without a key is always a new one.

## For code

`App::toast(Toast)` shows one; `App::close_toast(key)` closes one by key.

```rust
s.toast(Toast::success("Saved").key("agent-save"));
s.toast(Toast::error("Could not reach TypeSafe").body(e.to_string()));
s.toast(Toast::info("Saving…").key("export").stays());
s.toast(
    Toast::info("Run finished")
        .action("Open chat", move |s: &mut App| s.open_chat(&sid))
        .lasts(Duration::from_secs(10)),
);
```

The list, the keys and the timers belong to `src/toasts.rs` (`Toasts`); drawing is
`src/ui/toasts.rs`: rune-kit's `Toast` cards in a stack of Oido's own, which keeps clear of
the section rail on the right. Time is counted in the app's frame
poll, which asks for the next frame only while a toast's time runs. Toasts are not kept: a
restart starts with none.

## For agents

Every agent has a `notify` tool, without choosing it: in its chats (and so in what a schedule
fires), and in tasks it hands to a teammate, plan steps and workflows' agent steps. A call gives a
`title`, an optional `body`, a `kind` (default info) and either `seconds` (1 to 300) or
`stays: true`; without either the kind's time applies. The toast's title starts with the agent's
name ("Scout: Report ready"). It has no buttons; clicking it opens the chat it came from (a
workflow's run has none, so the click only closes it).

A chat or a task may show one toast every 5 s. One sooner is dropped, and the agent is told so;
it is told "Shown." otherwise. The tool shows text only, on this screen: it sends nothing out, so
the guardrails do not count it as an action.

The tool is `src/toast_tool.rs`; a worker's call is handed to the UI thread, where the toasts
are (`delegate::notify`).

## Phases

1. **Core and UI** (done) — `Toasts` (kinds, durations, keys, line, pausing), the stack with icons,
   actions, close, countdown bar and Esc. Done when unit tests cover the timing rules and a
   headless render shows the stack.
2. **Agent tool** (done) — `notify`, on for every agent, in chats, schedules and workflows; rate limit;
   click opens the chat.
3. **Polish** — motion checked live (enter and leave, reduced motion), a toast's height change
   when replaced, the first callers in the app.

Not planned: a history of past toasts, desktop-notification fallback, buttons from agents,
moving the screens' own one-off notices to toasts.
