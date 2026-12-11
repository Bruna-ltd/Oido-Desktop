//! The toasts on screen, stacked at the bottom right (docs/toasts.md); their state is
//! `crate::toasts`.

use std::time::Instant;

use rune::{El, col, el, icon};
use rune_kit::{Kit, Toast as Card};

use super::{icons, rail};
use crate::app::App;
use crate::toasts::{Kind, Shown};

/// The width of a toast card (rune-kit's), for the countdown bar.
const WIDTH: f32 = 320.0;
/// How far the countdown bar stays from the card's rounded corners.
const BAR_INSET: f32 = 8.0;
/// The stack's distance from the screen's right edge (past the rail) and from the bottom, and
/// between toasts (rune-kit's `ToastRegion`'s, which sits against the window's edge instead).
const RIGHT: f32 = 24.0;
const BOTTOM: f32 = 48.0;
const GAP: f32 = 12.0;

/// The stack, or none when no toast shows.
pub fn build(s: &App, k: &Kit) -> Option<El> {
    let shown = s.toasts.on_screen();
    if shown.is_empty() {
        return None;
    }
    let now = Instant::now();
    Some(
        col()
            .key("toast-region")
            .role("region")
            .label("Notifications")
            .pin(None, None, Some(rail::width(s) + RIGHT), Some(BOTTOM))
            .gap(GAP)
            .children(shown.iter().map(|t| card(s, t, now, k))),
    )
}

fn card(s: &App, t: &Shown, now: Instant, k: &Kit) -> El {
    let id = t.id;
    let (glyph, state) = match t.toast.kind {
        Kind::Info => (&icons::TOAST_INFO, &k.c.info),
        Kind::Success => (&icons::TOAST_SUCCESS, &k.c.success),
        Kind::Warning => (&icons::TOAST_WARNING, &k.c.warning),
        Kind::Error => (&icons::TOAST_ERROR, &k.c.danger),
    };
    let mut c = Card::new(format!("toast-{id}"), t.toast.title.clone())
        .lead(icon(glyph, 16.0).color(state.icon))
        .on_close(move |s: &mut App| s.toasts.close(id, Instant::now()));
    if let Some(body) = &t.toast.body {
        c = c.description(body.clone());
    }
    for (i, a) in t.toast.actions.iter().enumerate() {
        let run = a.run.clone();
        c = c.action(k, &a.label, i == 0, move |s: &mut App, _| {
            run(s);
            s.toasts.close(id, Instant::now());
        });
    }
    let mut card = c
        .build(k)
        .on_hover_change(move |s: &mut App, inside, _| s.toasts.hover(id, inside, Instant::now()));
    // An agent's toast opens its chat when clicked, and closes.
    if let Some(sid) = t.toast.chat.clone() {
        card = card
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut App| {
                s.toasts.close(id, Instant::now());
                s.open_chat(&sid);
            });
    }
    if let Some(left) = s.toasts.left_fraction(id, now) {
        card = card.child(
            el().key("countdown")
                .a11y_hidden()
                .pin(Some(BAR_INSET), None, None, Some(0.0))
                .size((WIDTH - 2.0 * BAR_INSET) * left, 2.0)
                .radius(1.0)
                .fill(state.icon),
        );
    }
    card
}
