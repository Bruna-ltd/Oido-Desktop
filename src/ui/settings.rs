//! The app's settings, in sections. Appearance: Oido's own look, the desktop's Omarchy theme, or
//! any one Omarchy theme. Schedules: whether they run. Browser: the connector, and when agents'
//! browser calls wait for you. Updates: this version, looking for a newer
//! one, and doing so on its own.

use rune::{Color, El, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Kit, Placement, Popover, Select, SelectAppearance, Switch,
    scroll_bar,
};

use crate::app::App;
use crate::theme::{Appearance, Colors, Look};
use crate::update::{Status, Updates, VERSION};

const COLUMN: f32 = 760.0;

pub fn screen(s: &App, k: &Kit, layer: &mut Vec<El>) -> El {
    col()
        .key("settings")
        .w_full()
        .h_full()
        .min_h(0.0)
        .items_center()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            col()
                .w_full()
                .max_w(COLUMN)
                .px(24.0)
                .py(24.0)
                .gap(24.0)
                .child(section("Appearance", vec![theme_row(s, k, layer)], k))
                .child(section("Schedules", vec![schedules_row(s, k)], k))
                .child(section(
                    "Context",
                    [router_row(s, k), score_row(s, k)]
                        .into_iter()
                        .chain(crate::plan::OFFERED.then(|| plan_row(s, k)))
                        .collect(),
                    k,
                ))
                .child(section(
                    "Memory",
                    vec![recall_row(s, k), notes_row(s, k)],
                    k,
                ))
                .child(section("Browser", browser_rows(s, k), k))
                .child(section("Voice notes", voice_rows(s, k), k))
                .child(section("Usage", vec![clear_usage_row(s, k)], k))
                .child(section(
                    "Updates",
                    vec![version_row(&s.updates, k), auto_update_row(&s.updates, k)],
                    k,
                )),
        )
}

/// This version and where updates stand, with the one thing to do next: check, or restart.
fn version_row(u: &Updates, k: &Kit) -> El {
    let button = |label: &str| Button::new(label).control_size(ControlSize::Small);
    let control = match &u.status {
        Status::Ready(_) => button("Restart now")
            .variant(ButtonVariant::Submit)
            .on_press_tx(|s: &mut App, tx: &mut Tx| s.restart_to_update(tx))
            .build(k),
        _ => button(if u.busy() {
            "Updating…"
        } else {
            "Check for updates"
        })
        .variant(ButtonVariant::Outline)
        .disabled(u.busy() || !u.available())
        .on_press(|s: &mut App| s.check_for_updates())
        .build(k),
    };
    setting(
        "version",
        &format!("Oido {VERSION}"),
        &status_line(u),
        control.key("update-action"),
        k,
    )
}

fn auto_update_row(u: &Updates, k: &Kit) -> El {
    setting(
        "auto-update",
        "Update automatically",
        "Looks for a new version at launch and every few hours, and installs it for the next launch.",
        Switch::new(u.auto)
            .label("Update automatically")
            .hide_label()
            .disabled(!u.available())
            .on_toggle(|s: &mut App| s.set_auto_update(!s.updates.auto))
            .build(k),
        k,
    )
}

/// Empties the Usage screen's history, after asking.
fn clear_usage_row(s: &App, k: &Kit) -> El {
    let button = |label: &str| Button::new(label).control_size(ControlSize::Small);
    let control = if s.usage.confirm_clear {
        row()
            .gap(8.0)
            .child(
                button("Keep it")
                    .variant(ButtonVariant::Ghost)
                    .on_press(|s: &mut App| s.usage.confirm_clear = false)
                    .build(k)
                    .key("clear-usage-keep"),
            )
            .child(
                button("Clear history")
                    .variant(ButtonVariant::Danger)
                    .on_press(|s: &mut App| s.clear_usage_history())
                    .build(k)
                    .key("clear-usage-confirm"),
            )
    } else {
        button("Clear usage history…")
            .variant(ButtonVariant::Outline)
            .on_press(|s: &mut App| s.usage.confirm_clear = true)
            .build(k)
            .key("clear-usage")
    };
    setting(
        "clear-usage",
        "Usage history",
        if s.usage.confirm_clear {
            "This empties the Usage screen for good. Chats keep their totals, and runs stay until they expire."
        } else {
            "Every model call is counted on the Usage screen and kept until you clear it."
        },
        control,
        k,
    )
}

/// The browser: whether the Oido Browser Connector is connected, what to paste into its Options,
/// and when agents' browser calls wait for you (see docs/browser.md).
fn browser_rows(s: &App, k: &Kit) -> Vec<El> {
    use crate::connector::approvals::Ask;
    let small = |label: &str| Button::new(label).control_size(ControlSize::Small);
    let status = match (s.connector.problem(), s.connector.connected()) {
        (Some(why), _) => format!("Not available: Oido {why}. Close what holds that port and restart Oido."),
        (None, true) => "Connected. Agents given the browser tool work in tabs of their own there.".to_owned(),
        (None, false) => "Not connected. Install the Oido Browser Connector in Chrome or Brave, open its Options, paste the base URL and token below, and save. Which sites agents may open is set there too.".to_owned(),
    };
    let base = format!("http://127.0.0.1:{}", crate::connector::PORT);
    let copy_base = base.clone();
    let a = s.guard.browser();
    let ask = |key: &str, chosen: Ask, pick: fn(&mut App, Ask)| {
        super::guard::choices(
            key,
            Ask::ALL.map(|v| (v, v.label().to_owned())),
            chosen,
            pick,
            k,
        )
    };
    vec![
        setting(
            "browser-status",
            "Oido Browser Connector",
            &status,
            el().size(10.0, 10.0)
                .radius(5.0)
                .fill(if s.connector.connected() {
                    k.c.success.icon
                } else {
                    k.c.text_faint
                }),
            k,
        ),
        setting(
            "browser-base",
            "Base URL",
            &base,
            small("Copy")
                .variant(ButtonVariant::Outline)
                .on_press_tx(move |_: &mut App, tx: &mut Tx| tx.copy(copy_base.clone()))
                .build(k)
                .key("browser-base-copy"),
            k,
        ),
        setting(
            "browser-token",
            "Token",
            "Paste it into the connector's Options. It lets the connector take commands from this Oido; a new one disconnects the old.",
            row()
                .gap(8.0)
                .child(
                    small("Copy")
                        .variant(ButtonVariant::Outline)
                        .on_press_tx(|s: &mut App, tx: &mut Tx| tx.copy(s.connector_token()))
                        .build(k)
                        .key("browser-token-copy"),
                )
                .child(
                    small("New token")
                        .variant(ButtonVariant::Ghost)
                        .on_press(|s: &mut App| {
                            s.new_connector_token();
                        })
                        .build(k)
                        .key("browser-token-new"),
                ),
            k,
        ),
        setting(
            "browser-open",
            "Opening pages",
            "An agent opens a page, or goes back, forward or reloads. The connector's allowlist decides which sites it can reach.",
            ask("browser-open", a.open, |s, v| {
                s.set_browser_approvals(crate::connector::Approvals {
                    open: v,
                    ..s.guard.browser()
                });
            }),
            k,
        ),
        setting(
            "browser-act",
            "Clicking and typing",
            if a.act == Ask::Never {
                "Never asking lets a page it reads steer clicks and typing on sites you are signed in to, without you seeing."
            } else {
                "An agent clicks, types, chooses or presses keys in one of its tabs."
            },
            ask("browser-act", a.act, |s, v| {
                s.set_browser_approvals(crate::connector::Approvals {
                    act: v,
                    ..s.guard.browser()
                });
            }),
            k,
        ),
    ]
}

fn router_row(s: &App, k: &Kit) -> El {
    setting(
        "route-bulk",
        "Sort messages with TypeSafe",
        "TypeSafe reads each message you send first. When it asks to read and judge many items, the agent reads them in a script, so they stay out of the chat. Needs TypeSafe connected; your message goes to TypeSafe.",
        Switch::new(s.route_bulk)
            .label("Sort messages with TypeSafe")
            .hide_label()
            .on_toggle(|s: &mut App| s.set_route_bulk(!s.route_bulk))
            .build(k),
        k,
    )
}

fn score_row(s: &App, k: &Kit) -> El {
    setting(
        "score-runs",
        "Spot runs worth a skill",
        "When a run finishes, TypeSafe reads its steps and, if it holds a fix or method no skill has yet, its chat offers to make one. Each agent can differ (its page, More options). Needs TypeSafe connected; each finished run's steps go to TypeSafe, with secrets hidden.",
        Switch::new(s.score_runs)
            .label("Spot runs worth a skill")
            .hide_label()
            .on_toggle(|s: &mut App| s.set_score_runs(!s.score_runs))
            .build(k),
        k,
    )
}

/// Voice notes sent to a channel bot, turned into words on this computer; and the speech model
/// that does it (docs/voice-notes.md).
fn voice_rows(s: &App, k: &Kit) -> Vec<El> {
    use crate::stt::{Model, model};
    let v = &s.voice;
    let switch = setting(
        "voice-on",
        "Turn voice notes into words",
        "A voice note sent to a channel bot is turned into words here, and the agent reads them; the microphone by the message box dictates the same way. No audio leaves this computer. Works for most European languages (English, Greek, Russian, Ukrainian, Spanish, German, French…); others come out wrong. Needs the speech model, about 670 MB, fetched once.",
        Switch::new(v.on)
            .label("Turn voice notes into words")
            .hide_label()
            .on_toggle(|s: &mut App| s.set_voice_on(!s.voice.on))
            .build(k),
        k,
    );
    let small = |label: &str| Button::new(label).control_size(ControlSize::Small);
    let mb = |b: u64| b / 1_000_000;
    let (help, control) = match &v.model {
        Model::Missing => (
            format!("Not downloaded ({} MB).", mb(model::total())),
            small("Download")
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut App| s.download_voice_model())
                .build(k),
        ),
        Model::Downloading(done) => (
            format!("Downloading… {} of {} MB.", mb(*done), mb(model::total())),
            small("Cancel")
                .variant(ButtonVariant::Ghost)
                .on_press(|s: &mut App| s.cancel_voice_download())
                .build(k),
        ),
        Model::Ready => (
            format!(
                "Parakeet TDT 0.6B v3 by NVIDIA (CC-BY-4.0), {} MB on this computer.",
                mb(model::total())
            ),
            small("Delete")
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut App| s.delete_voice_model())
                .build(k),
        ),
        Model::Failed(why) => (
            format!("Could not get it: {why}."),
            small("Try again")
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut App| s.download_voice_model())
                .build(k),
        ),
    };
    vec![
        switch,
        setting(
            "voice-model",
            "Speech model",
            &help,
            control.key("voice-model-action"),
            k,
        ),
    ]
}

fn recall_row(s: &App, k: &Kit) -> El {
    setting(
        "recall-on",
        "Recall earlier chats",
        "Agents can search what you and they said in their other chats, when you refer to something from before. Each agent searches only its own chats; nothing leaves this computer.",
        Switch::new(s.recall_on)
            .label("Recall earlier chats")
            .hide_label()
            .on_toggle(|s: &mut App| s.set_recall_on(!s.recall_on))
            .build(k),
        k,
    )
}

fn notes_row(s: &App, k: &Kit) -> El {
    let saved = s.notes.len();
    let kept = match saved {
        0 => "None kept yet.".to_owned(),
        1 => "1 kept; each agent's page lists its own.".to_owned(),
        n => format!("{n} kept; each agent's page lists its own."),
    };
    setting(
        "notes-on",
        "Keep notes",
        &format!(
            "When you tell an agent to remember something, or correct it on something that will come up again, it proposes a short note; it is kept only if you allow it, and goes with the agent's instructions from then on. Off, no notes are proposed or used, and the saved ones stay. {kept}"
        ),
        Switch::new(s.notes_on)
            .label("Keep notes")
            .hide_label()
            .on_toggle(|s: &mut App| s.set_notes_on(!s.notes_on))
            .build(k),
        k,
    )
}

fn plan_row(s: &App, k: &Kit) -> El {
    setting(
        "plan-on",
        "Plan multi-step requests",
        "In an agent that has a working folder, TypeSafe judges each message you send. A request that takes several steps is planned first, the steps run one after another, and the plan is kept in the folder's .oido folder. While a plan is open, your next message is placed against it. Needs TypeSafe connected; your message goes to TypeSafe.",
        Switch::new(s.plan_on)
            .label("Plan multi-step requests")
            .hide_label()
            .on_toggle(|s: &mut App| s.set_plan_on(!s.plan_on))
            .build(k),
        k,
    )
}

fn schedules_row(s: &App, k: &Kit) -> El {
    setting(
        "run-schedules",
        "Run schedules",
        "Schedules fire on their own while Oido is open. Off, none do until you turn this on again.",
        Switch::new(s.run_schedules)
            .label("Run schedules")
            .hide_label()
            .on_toggle(|s: &mut App| s.set_run_schedules(!s.run_schedules))
            .build(k),
        k,
    )
}

/// Where updates stand, in words.
fn status_line(u: &Updates) -> String {
    match &u.status {
        Status::Idle if !u.available() => "Development builds do not update themselves.".to_owned(),
        Status::Idle => "Updates come from Oido's releases on GitHub.".to_owned(),
        Status::Checking => "Looking for a new version…".to_owned(),
        Status::UpToDate => "This is the newest version.".to_owned(),
        Status::Installing(v) => format!("Installing Oido {v}…"),
        Status::Ready(v) => format!("Oido {v} is installed. Restart to use it."),
        Status::Failed(why) => format!("Could not update: {why}."),
    }
}

/// A titled group of setting rows on one card, rules between them.
pub(super) fn section(title: &str, rows: Vec<El>, k: &Kit) -> El {
    section_with(title, None, rows, k)
}

/// A [`section`] with a picture before its title.
pub(super) fn section_with(title: &str, lead: Option<El>, rows: Vec<El>, k: &Kit) -> El {
    let c = &k.c;
    let mut card = col()
        .w_full()
        .radius(k.radius.lg)
        .fill(c.layer_01)
        .border(1.0, c.border_muted);
    for (i, r) in rows.into_iter().enumerate() {
        if i > 0 {
            card = card.child(el().w_full().h(1.0).fill(c.border_muted));
        }
        card = card.child(r);
    }
    col()
        .key(format!("section-{}", title.to_lowercase()))
        .w_full()
        .gap(8.0)
        .role("group")
        .label(title.to_owned())
        .child(
            row().gap(8.0).center_y().px(4.0).children(lead).child(
                text(title.to_owned())
                    .font(k.ty.body_medium)
                    .color(c.text_base),
            ),
        )
        .child(card)
}

/// One setting: its name and what it does on the left, its control on the right.
pub(super) fn setting(key: &str, name: &str, help: &str, control: El, k: &Kit) -> El {
    row()
        .key(format!("setting-{key}"))
        .w_full()
        .padding(16.0)
        .gap(16.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(name.to_owned())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base),
                )
                .child(
                    text(help.to_owned())
                        .font(k.ty.caption())
                        .color(k.c.text_muted)
                        .wrap(),
                ),
        )
        .child(control)
}

/// The theme list's rows are this tall, and it grows to this many before it scrolls.
const ROW: f32 = 32.0;
const MAX_ROWS: f32 = 9.5;
const LIST_WIDTH: f32 = 280.0;

pub(super) fn theme_row(s: &App, k: &Kit, layer: &mut Vec<El>) -> El {
    let offered = choices(&s.look);
    let current = offered.iter().find(|ch| ch.appearance == s.look.appearance);
    let trigger = Select::new::<&str>("theme-value", &[])
        .current(current.map(|ch| ch.label.as_str()))
        // A chosen theme that is gone shows what is worn instead: Oido's own.
        .placeholder("Oido")
        .label("Theme")
        .appearance(SelectAppearance::Field)
        .width(LIST_WIDTH)
        .open(s.theme_open)
        .trigger(k)
        .on_press_tx(|s: &mut App, tx: &mut Tx| {
            s.theme_open ^= true;
            if s.theme_open {
                tx.scroll_into_view(row_key(&s.look.appearance));
            }
        });
    let popover = Popover::new("theme")
        .trigger(trigger)
        .label("Theme")
        .placement(Placement::BottomStart)
        .padding(0.0)
        .open(s.theme_open)
        .on_close(|s: &mut App| s.theme_open = false);
    let field = if s.theme_open {
        popover
            .child(theme_list(&offered, &s.look.appearance, k))
            .build(k, layer)
    } else {
        popover.build(k, layer)
    };
    let help = if s.look.themes.is_empty() {
        "Oido's own dark look. Omarchy's themes are offered here when Omarchy is installed."
    } else {
        "Oido's own look, the desktop's Omarchy theme as it changes, or any Omarchy theme."
    };
    setting(
        "theme",
        "Theme",
        help,
        row()
            .gap(10.0)
            .center_y()
            .child(swatch(s.look.colors(), 28.0, k).key("theme-swatch"))
            // Wrapped: the popover places its list against the field's own key.
            .child(row().child(field)),
        k,
    )
}

/// Every theme on offer, each with its colours, scrolling past [`MAX_ROWS`].
fn theme_list(offered: &[Choice], worn: &Appearance, k: &Kit) -> El {
    let rows = col().key("rows").w_full().gap(0.0).children(
        offered
            .iter()
            .map(|ch| theme_option(ch, *worn == ch.appearance, k)),
    );
    let viewport = col()
        .key("viewport")
        .role("listbox")
        .label("Themes")
        .w_full()
        .h((offered.len() as f32).min(MAX_ROWS) * ROW)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_soft(0.0)
        .child(rows);
    col()
        .w(LIST_WIDTH)
        .padding(4.0)
        .child(scroll_bar(k, "theme-scroll-area", "viewport", viewport).w_full())
}

fn theme_option(ch: &Choice, chosen: bool, k: &Kit) -> El {
    let c = &k.c;
    let appearance = ch.appearance.clone();
    let mut words = row()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(6.0)
        .center_y()
        .child(
            text(ch.label.clone())
                .font(k.ty.ui_compact)
                .color(c.text_base)
                .truncate(),
        );
    if let Some(detail) = &ch.detail {
        words = words.child(
            text(detail.clone())
                .font(k.ty.small)
                .color(c.text_faint)
                .truncate(),
        );
    }
    let r = row()
        .key(row_key(&ch.appearance))
        .role("option")
        .label(ch.label.clone())
        .focusable(true)
        .focus_selected(chosen)
        .w_full()
        .h(ROW)
        .px(6.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .child(swatch(ch.colors, 20.0, k))
        .child(words)
        .child(
            icon(k.glyph.check_small, 14.0)
                .color(c.icon_base)
                .opacity(if chosen { 1.0 } else { 0.0 }),
        )
        .on_press(move |s: &mut App| {
            s.theme_open = false;
            s.set_appearance(appearance.clone());
        });
    k.interactive(r)
}

fn row_key(appearance: &Appearance) -> String {
    match appearance {
        Appearance::Oido => "theme-oido".to_owned(),
        Appearance::System => "theme-system".to_owned(),
        Appearance::Omarchy(slug) => format!("theme-omarchy-{slug}"),
    }
}

/// One theme the list offers: the name it shows, a note after it, and the colours it wears.
struct Choice {
    label: String,
    detail: Option<String>,
    colors: Colors,
    appearance: Appearance,
}

/// What the theme list offers: Oido, the desktop's theme when Omarchy has one, then every
/// installed Omarchy theme.
fn choices(look: &Look) -> Vec<Choice> {
    let mut out = vec![Choice {
        label: "Oido".to_owned(),
        detail: None,
        colors: Colors::oido(),
        appearance: Appearance::Oido,
    }];
    if let Some(system) = &look.system {
        out.push(Choice {
            label: "Match Omarchy".to_owned(),
            detail: Some(system.title()),
            colors: system.colors,
            appearance: Appearance::System,
        });
    }
    out.extend(look.themes.iter().map(|t| Choice {
        label: t.title(),
        detail: None,
        colors: t.colors,
        appearance: Appearance::Omarchy(t.slug.clone()),
    }));
    out
}

/// A look in small: its accent and role colours as dots on its background, `height` tall.
fn swatch(colors: Colors, height: f32, k: &Kit) -> El {
    let d = (height * 0.3).round();
    let dot = |fill: Color| el().size(d, d).radius(d / 2.0).fill(fill);
    row()
        .h(height)
        .px(height * 0.28)
        .gap(height * 0.14)
        .center_y()
        .radius(k.radius.sm)
        .fill(colors.bg)
        .border(1.0, k.c.border_muted)
        .a11y_hidden()
        .children([colors.accent, colors.green, colors.amber, colors.violet].map(dot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::omarchy;

    #[test]
    fn the_list_offers_oido_the_desktops_theme_and_each_installed_one() {
        let theme = |slug: &str| omarchy::Theme {
            slug: slug.to_owned(),
            colors: Colors::oido(),
        };
        let mut look = Look {
            appearance: Appearance::Oido,
            themes: vec![theme("tokyo-night")],
            system: Some(theme("kanagawa")),
        };
        let names: Vec<String> = choices(&look).into_iter().map(|ch| ch.label).collect();
        assert_eq!(names, ["Oido", "Match Omarchy", "Tokyo Night"]);
        look.system = None;
        assert_eq!(
            choices(&look).len(),
            2,
            "no desktop theme, nothing to match"
        );
    }
}
