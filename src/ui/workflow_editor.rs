//! The workflow editor: the steps as a stack of cards, each with the boxes of its kind, and a
//! list of steps inside a card for each branch or loop it holds. What is wrong with what is
//! typed is listed above the buttons.

use rune::{Align, El, ScrollSpec, Side, TextEdit, col, el, row, text, text_input};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Kit, PopupItem, PopupList, SegmentedControl, Select,
    SelectAppearance, Switch,
};

use super::workflow_graph;
use crate::app::App;
use crate::flow_editor::Complete;
use crate::picker::Item;
use crate::workflow::cond;
use crate::workflow::definition::{
    FLOW, FOR_EACH, FieldKind, GENERATE, PARALLEL, SWITCH, TOOL, TRY, WHILE, retried_alone,
};
use crate::workflow::editor::{
    ArgKind, Block, Editor, INPUT_KINDS, KINDS, Loc, Menu, Node, ParamSpec, Part, Place, Refs,
    Target, TriggerKind, params_of, specs,
};

pub fn screen(s: &App, k: &Kit, layer: &mut Vec<El>) -> El {
    let Some(ed) = &s.wf_editor else {
        return el();
    };
    graph(s, ed, k, layer)
}

/// The bar along the top, as n8n has it: back to the list and the workflow's name on the left;
/// where it stands, then Check, Save and Publish on the right. Publish makes what is saved the
/// live copy; Unpublish and Revert show when there is a live copy to take down or go back to.
fn top_bar(s: &App, ed: &Editor, k: &Kit) -> El {
    let c = &k.c;
    let saved = ed
        .workflow
        .as_ref()
        .and_then(|id| s.workflows.iter().find(|w| &w.id == id));
    let live = saved.is_some_and(|w| w.live().is_some());
    let changed = saved.is_none_or(|w| w.has_unpublished_changes());
    let (state, quiet) = match (live, changed) {
        (false, _) => ("Draft · not published", false),
        (true, true) => ("Published · changes not published", false),
        (true, false) => ("Published", true),
    };
    let button = |label: &str, variant: ButtonVariant, key: &str| {
        Button::new(label.to_owned())
            .variant(variant)
            .control_size(ControlSize::Regular)
            .build(k)
            .key(key.to_owned())
    };
    let style = rune::TextStyle {
        line_height: 22.0,
        ..k.ty.body_medium
    };
    // The name gives up width first, down to a short one, so the buttons are never cut off.
    let name = row()
        .w(280.0)
        .shrink()
        .min_w(140.0)
        .px(10.0)
        .py(5.0)
        .radius(k.radius.md)
        .border(
            1.0,
            if ed.name.focused {
                c.border_strong
            } else {
                rune::Color::TRANSPARENT
            },
        )
        .child(
            text_input(&ed.name, style)
                .key("wfe-name")
                .w_full()
                .color(c.text_base)
                .placeholder("Name this workflow".to_owned(), c.text_faint)
                .caret(c.text_base, k.selection())
                .label("Workflow name".to_owned())
                .on_edit(|s: &mut App| s.editor_text(&Target::Name)),
        );
    let bar =
        row()
            .key("wfe-bar")
            .w_full()
            .center_y()
            .gap(10.0)
            .px(16.0)
            .py(10.0)
            .child(
                button("← Workflows", ButtonVariant::Ghost, "wfe-cancel")
                    .help("Back to the list. Your changes are already kept.")
                    .on_press(|s: &mut App| s.cancel_editor()),
            )
            .child(el().w(1.0).h(20.0).fill(c.border_muted))
            .child(name)
            .child(el().grow(1.0))
            // When the window is narrow, what is on the right goes onto a second line rather than off
            // the edge.
            .child(
                row()
                    .shrink()
                    .flex_wrap()
                    .justify_end()
                    .center_y()
                    .gap(10.0)
                    .children(s.has_last_run().then(|| {
                        let on = s.wf_graph.show_last;
                        button(
                            if on { "Hide last run" } else { "Show last run" },
                            ButtonVariant::Ghost,
                            "wfg-last-run",
                        )
                        .on_press(move |s: &mut App| {
                            s.hide_run();
                            s.wf_graph.show_last = !on;
                        })
                    }))
                    .child(
                        text(if s.editor_saved() {
                            "Saved"
                        } else {
                            "Unsaved changes"
                        })
                        .font(k.ty.small)
                        .color(c.text_faint),
                    )
                    .child(text(state).font(k.ty.small).color(if quiet {
                        c.text_muted
                    } else {
                        c.warning.icon
                    }))
                    .children((live && changed).then(|| {
                        button("Revert", ButtonVariant::Ghost, "wfe-revert")
                            .help("Drop the changes made since it was published")
                            .on_press(|s: &mut App| s.revert_editor())
                    }))
                    .children(live.then(|| {
                        button("Unpublish", ButtonVariant::Ghost, "wfe-unpublish")
                    .help("Nothing runs it, and its schedule stops, until it is published again")
                    .on_press(|s: &mut App| s.unpublish_editor())
                    }))
                    .child(
                        button("Check", ButtonVariant::Ghost, "wfe-check")
                            .on_press(|s: &mut App| s.check_editor()),
                    )
                    .child(
                        button("Save", ButtonVariant::Outline, "wfe-save")
                            .on_press(|s: &mut App| s.save_editor()),
                    )
                    .child(
                        button("Publish", ButtonVariant::Submit, "wfe-publish")
                            .help("Save, then make this the version that agents and schedules run")
                            .on_press(|s: &mut App| s.publish_editor()),
                    ),
            );
    col()
        .w_full()
        .child(bar)
        .child(el().w_full().h(1.0).fill(c.border_muted))
}

/// Name, what it is for, who owns it, and what a run is given.
fn basics(s: &App, ed: &Editor, k: &Kit, layer: &mut Vec<El>) -> El {
    col()
        .w_full()
        .gap(14.0)
        .child(field(
            "What it is for",
            &ed.goal,
            "wfe-goal",
            "One line, shown on the page",
            1,
            None,
            k,
            |s: &mut App| s.editor_text(&Target::Goal),
        ))
        .children(unpublished(s, ed, k))
        .child(agent_row(s, ed, k, layer))
        .child(inputs(s, ed, k, layer))
        .children(to_script_row(s, ed, k))
}

/// Turns a workflow of steps into a script that does the same. One way, so it asks first.
fn to_script_row(s: &App, ed: &Editor, k: &Kit) -> Option<El> {
    if ed.script.is_some() || ed.steps.is_empty() {
        return None;
    }
    let c = &k.c;
    let mut out = col().key("wfe-to-script").w_full().gap(6.0);
    if s.wf_confirm_script {
        out = out
            .child(
                text("The steps become code here, and cannot be steps again. The published copy stays as it is until you publish.")
                    .font(k.ty.caption())
                    .color(c.text_muted)
                    .wrap(),
            )
            .child(
                row()
                    .gap(8.0)
                    .child(
                        small("Turn it into a script", ButtonVariant::Outline)
                            .on_press(|s: &mut App| s.editor_to_script())
                            .build(k)
                            .key("wfe-to-script-yes"),
                    )
                    .child(
                        small("Keep the steps", ButtonVariant::Ghost)
                            .on_press(|s: &mut App| s.wf_confirm_script = false)
                            .build(k)
                            .key("wfe-to-script-no"),
                    ),
            );
    } else {
        out = out.child(
            row().child(
                small("Write it as a script…", ButtonVariant::Ghost)
                    .help("The same workflow as code you can edit")
                    .on_press(|s: &mut App| s.wf_confirm_script = true)
                    .build(k)
                    .key("wfe-to-script-ask"),
            ),
        );
    }
    Some(out)
}

/// What the saved draft changes from the published copy, when there is one and they differ: the
/// question to answer before pressing Publish.
fn unpublished(s: &App, ed: &Editor, k: &Kit) -> Option<El> {
    let w = s
        .workflows
        .iter()
        .find(|w| ed.workflow.as_ref() == Some(&w.id))?;
    let lines = crate::workflow::changes(w.live()?, &w.definition);
    if lines.is_empty() {
        return None;
    }
    Some(
        col()
            .key("wfe-changes")
            .w_full()
            .gap(4.0)
            .child(
                text("Not published yet")
                    .font(k.ty.small_medium)
                    .color(k.c.text_base),
            )
            .children(lines.into_iter().map(|l| {
                text(format!("· {l}"))
                    .font(k.ty.caption())
                    .color(k.c.text_muted)
                    .wrap()
            })),
    )
}

/// When it is done, what is wrong with it, and a test run.
fn tail(s: &App, ed: &Editor, k: &Kit) -> El {
    let mut out = col().w_full().gap(14.0).child(field(
        "Done when",
        &ed.success,
        "wfe-success",
        "What shows a run did its job",
        1,
        None,
        k,
        |s: &mut App| s.editor_text(&Target::Success),
    ));
    if !ed.problems.is_empty() {
        out = out.child(col().key("wfe-problems").w_full().gap(4.0).children(
            ed.problems.iter().map(|p| {
                text(p.clone())
                    .font(k.ty.caption())
                    .color(k.c.warning.icon)
                    .wrap()
                    .selectable(true)
            }),
        ));
    }
    out.child(test_run(s, ed, k))
}

/// The steps as boxes and wires, with the form of the selected one beside them.
fn graph(s: &App, ed: &Editor, k: &Kit, layer: &mut Vec<El>) -> El {
    let page = col()
        .key("workflow-editor")
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .child(top_bar(s, ed, k))
        .child(
            col()
                .grow(1.0)
                .min_h(0.0)
                .padding(16.0)
                .gap(12.0)
                .children(workflow_graph::banner(s, ed, k))
                .child(
                    row()
                        .grow(1.0)
                        .min_h(0.0)
                        .gap(16.0)
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .min_h(0.0)
                                .gap(12.0)
                                .child(match &ed.script {
                                    Some(code) => script_view(s, ed, code, k, layer),
                                    None => workflow_graph::view(s, ed, k, layer),
                                })
                                .children(super::workflow_logs::panel(s, ed, k)),
                        )
                        .children(side(s, ed, k, layer)),
                ),
        );
    super::workflow_node::window(s, ed, k, layer);
    page
}

/// A script workflow's code: coloured as Rust (Rhai reads much the same), numbered, with what
/// the checker found underlined (the list is with the settings). At the caret hangs a card with
/// the call it is in and the ways to finish what is typed. Checked again as it is typed.
fn script_view(s: &App, ed: &Editor, code: &TextEdit, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let style = k.ty.mono.lh(20.0);
    let src = code.text.as_str();
    let found = rune_kit::syntax::highlight(Some("rust"), src);
    let mut spans = rune_kit::syntax::SyntaxTheme::from_kit(k).spans(&found, 0);
    let caret = code.range().1;
    for p in &ed.script_report.problems {
        let (start, end) = word_at(src, p.line, p.column);
        // The word still being typed is not marked yet.
        if code.focused && (start..=end).contains(&caret) {
            continue;
        }
        spans.push(rune::Span::new(start, end).underline(c.danger.icon));
    }
    let input = text_input(code, style)
        .key("wfe-script-code".to_owned())
        .w_full()
        .on_layout_tx(|s: &mut App, [_, _, w, _], tx| {
            if (s.wf_code_width - w).abs() > 0.5 {
                s.wf_code_width = w;
            } else {
                tx.live_only();
            }
        })
        .color(c.text_base)
        .caret(c.text_base, k.selection())
        .label("Script".to_owned())
        .spans(spans)
        .on_edit(|s: &mut App| s.editor_text(&Target::Script))
        .on_input_change(|s: &mut App, _| s.check_script())
        .on_input_key(|s: &mut App, key, _| s.script_key(key))
        .on_submit(|s: &mut App, _| s.script_newline());
    // The text and, over it, the mark at the caret the card hangs from.
    let text_area =
        col()
            .grow(1.0)
            .min_w(0.0)
            .child(input)
            .child(caret_marker(code, style, s.wf_code_width));
    let view = col().key("wfe-script").grow(1.0).min_h(0.0).child(
        col()
            .grow(1.0)
            .min_h(0.0)
            .px(14.0)
            .py(12.0)
            .radius(k.radius.md)
            .fill(c.layer_01)
            .border(
                1.0,
                if code.focused {
                    c.border_strong
                } else {
                    c.border_base
                },
            )
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(line_numbers(s, ed, code, style, k))
                    .child(text_area),
            ),
    );
    let view = view.child(ai_bar(s, ed, k));
    if let Some(help) = script_help(s, k) {
        let card = rune_kit::popover::raised(k, help, k.radius.md);
        layer.push(rune_kit::popover::anchored(
            k,
            card,
            CARET,
            rune_kit::Placement::BottomStart,
            2.0,
        ));
    }
    view
}

/// "Ask AI" under the code: a box for what to write or change, and a button to fix what the check
/// found, with what the AI last said.
fn ai_bar(s: &App, ed: &Editor, k: &Kit) -> El {
    let c = &k.c;
    let ai = &s.wf_ai;
    let mut buttons = row().gap(8.0).center_y();
    if ai.running {
        buttons = buttons.child(
            text("The AI is writing…")
                .font(k.ty.small)
                .color(c.text_muted),
        );
    } else {
        buttons = buttons.child(
            small("Ask AI", ButtonVariant::Outline)
                .on_press(|s: &mut App| s.ask_script_ai(false))
                .build(k)
                .key("wfe-ai-ask"),
        );
        if !ed.script_report.problems.is_empty() {
            buttons = buttons.child(
                small("Fix problems", ButtonVariant::Ghost)
                    .help("Have the AI fix what the check found")
                    .on_press(|s: &mut App| s.ask_script_ai(true))
                    .build(k)
                    .key("wfe-ai-fix"),
            );
        }
    }
    let mut out = col().key("wfe-ai").w_full().gap(6.0).pt(8.0).child(
        row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .px(12.0)
                    .py(6.0)
                    .radius(k.radius.md)
                    .border(
                        1.0,
                        if ai.asked.focused {
                            c.border_strong
                        } else {
                            c.border_base
                        },
                    )
                    .child(
                        text_input(&ai.asked, crate::theme::ty::field(k))
                            .key("wfe-ai-asked".to_owned())
                            .w_full()
                            .color(c.text_base)
                            .placeholder(
                                "Ask the AI to write or change the script".to_owned(),
                                c.text_faint,
                            )
                            .caret(c.text_base, k.selection())
                            .label("Ask the AI".to_owned())
                            .on_edit(|s: &mut App| &mut s.wf_ai.asked)
                            .on_submit(|s: &mut App, _| s.ask_script_ai(false)),
                    ),
            )
            .child(buttons),
    );
    if let Some(note) = &ai.notice {
        out = out.child(
            text(note.clone())
                .font(k.ty.caption())
                .color(c.text_muted)
                .wrap(),
        );
    }
    out
}

/// The key of the mark at the script's caret, which the help card hangs from.
const CARET: &str = "wfe-script-caret";

/// An empty mark where the caret is in the script, one line tall, for the help card to hang from.
fn caret_marker(code: &TextEdit, style: rune::TextStyle, wide: f32) -> El {
    let (x, y) = caret_at(&code.text, code.range().1, style, wide);
    el().key(CARET).w(1.0).h(style.line_height).absolute(x, y)
}

/// Where byte `caret` of `src` is drawn, in points from the text's top left, when it is laid out
/// `wide` points wide in `style`: the lines before it, each as tall as it wraps to, then its own
/// line up to it.
fn caret_at(src: &str, caret: usize, style: rune::TextStyle, wide: f32) -> (f32, f32) {
    let row_h = style.line_height;
    let height = |t: &str| {
        if wide > 0.0 && !t.is_empty() {
            rune::text::measure(t, &[], style, Some(wide)).1.max(row_h)
        } else {
            row_h
        }
    };
    let head = &src[..caret.min(src.len())];
    let line_start = head.rfind('\n').map_or(0, |i| i + 1);
    let y: f32 = src[..line_start].split_terminator('\n').map(height).sum();
    let mine = &head[line_start..];
    let rows = height(mine);
    // The caret's row starts after the last space that leaves the text before it on the rows
    // above.
    let mut row_start = 0;
    if rows > row_h {
        for (i, ch) in mine.char_indices().rev() {
            if ch == ' ' && height(&mine[..i]) < rows {
                row_start = i + 1;
                break;
            }
        }
    }
    let x = rune::text::advance(&mine[row_start..], style);
    (x, y + rows - row_h)
}

/// The script's line numbers, each as tall as its line is laid out (a long line wraps onto more
/// rows), with the caret's line brighter and a line with a problem in the danger colour.
fn line_numbers(s: &App, ed: &Editor, code: &TextEdit, style: rune::TextStyle, k: &Kit) -> El {
    let c = &k.c;
    let row_h = style.line_height;
    let caret_line = code.text[..code.range().1].matches('\n').count() + 1;
    let bad: std::collections::BTreeSet<usize> =
        ed.script_report.problems.iter().map(|p| p.line).collect();
    let lines: Vec<&str> = code.text.split('\n').collect();
    let digits = lines.len().to_string().len().max(2);
    let wide = s.wf_code_width;
    col()
        .key("wfe-script-lines")
        .w(digits as f32 * 9.0 + 4.0)
        .children(lines.iter().enumerate().map(|(i, line)| {
            let n = i + 1;
            let h = if wide > 0.0 && !line.is_empty() {
                rune::text::measure(line, &[], style, Some(wide))
                    .1
                    .max(row_h)
            } else {
                row_h
            };
            let color = if bad.contains(&n) {
                c.danger.icon
            } else if code.focused && n == caret_line {
                c.text_base
            } else {
                c.text_faint
            };
            col()
                .w_full()
                .h(h)
                .items_end()
                .child(text(n.to_string()).font(style).color(color))
        }))
}

/// The call the caret is in, with what it takes and gives, and the ways to finish what is typed.
fn script_help(s: &App, k: &Kit) -> Option<El> {
    let c = &k.c;
    let sig = s.script_signature();
    let found = s.script_completions();
    if sig.is_none() && found.is_none() {
        return None;
    }
    let mut out = col()
        .key("wfe-script-help")
        .w(360.0)
        .gap(6.0)
        .px(12.0)
        .py(10.0);
    if let Some(sig) = sig {
        let params = sig
            .params
            .iter()
            .map(|p| format!("{}{}: {}", p.name, if p.required { "" } else { "?" }, p.ty))
            .collect::<Vec<_>>()
            .join(", ");
        out = out
            .child(
                text(format!("{}   → {}", sig.call, sig.gives))
                    .font(k.ty.mono)
                    .color(c.text_base),
            )
            .child(text(params).font(k.ty.mono).color(c.text_muted).wrap());
        if !sig.description.is_empty() {
            out = out.child(
                text(sig.description)
                    .font(k.ty.caption())
                    .color(c.text_muted)
                    .wrap(),
            );
        }
    }
    if let Some(found) = found {
        let active = s.wf_suggest.active.min(found.items.len() - 1);
        out = out.child(
            col()
                .w_full()
                .gap(2.0)
                .children(found.items.iter().enumerate().map(|(i, item)| {
                    let row_el = row()
                        .key(format!("wfe-script-finish-{i}"))
                        .w_full()
                        .gap(12.0)
                        .px(6.0)
                        .py(2.0)
                        .radius(k.radius.sm)
                        .child(text(item.label.clone()).font(k.ty.mono).color(c.text_base))
                        .child(el().grow(1.0))
                        .child(
                            text(item.detail.clone())
                                .font(k.ty.caption())
                                .color(c.text_muted),
                        )
                        .on_press(move |s: &mut App| s.script_complete(i));
                    if i == active {
                        row_el.fill(c.layer_02)
                    } else {
                        row_el
                    }
                })),
        );
        out = out.child(
            text("↑↓ to move · Tab or Return to take · Esc to hide")
                .font(k.ty.caption())
                .color(c.text_faint),
        );
    }
    Some(out)
}

/// The byte range of the word at 1-based `line` and `column` of `src`, at least one character, so
/// a problem's mark has something to underline.
fn word_at(src: &str, line: usize, column: usize) -> (usize, usize) {
    let start_of_line: usize = src
        .split_inclusive('\n')
        .take(line.saturating_sub(1))
        .map(str::len)
        .sum();
    let rest = &src[start_of_line.min(src.len())..];
    let col = rest
        .char_indices()
        .nth(column.saturating_sub(1))
        .map_or(rest.len(), |(i, _)| i);
    let start = start_of_line + col;
    let word = src[start.min(src.len())..]
        .find(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == ':' || ch == '#'))
        .unwrap_or(src.len() - start.min(src.len()));
    let end = (start + word.max(1)).min(src.len());
    (src.floor_char_boundary(start), src.ceil_char_boundary(end))
}

/// The panel at the right: the workflow's own settings, the list of steps to add, or the trigger.
/// A selected step has its own window instead.
fn side(s: &App, ed: &Editor, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    (s.picker_place().is_some() || s.selected_step().is_none()).then(|| inspector(s, ed, k, layer))
}

/// The form of the selected step, or the workflow's own when nothing is selected.
fn inspector(s: &App, ed: &Editor, k: &Kit, layer: &mut Vec<El>) -> El {
    if s.picker_place().is_some() {
        return super::workflow_picker::panel(s, k);
    }
    let mut out = col()
        .key("wfg-inspector")
        .w(workflow_graph::INSPECTOR_W)
        .h_full()
        .min_h(0.0)
        .gap(14.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    if s.wf_graph.on_trigger {
        out = out.child(trigger_form(s, ed, k, layer));
    } else {
        let c = &k.c;
        out = out
                .child(
                    col()
                        .gap(2.0)
                        .child(
                            text("Workflow settings")
                                .font(k.ty.body_medium)
                                .color(c.text_base),
                        )
                        .child(
                            text("Name, who runs it, what it takes, and when it counts as done. Double-press a step to open it.")
                                .font(k.ty.caption())
                                .color(c.text_muted)
                                .wrap(),
                        ),
                )
                .child(basics(s, ed, k, layer))
                .child(el().w_full().h(1.0).fill(c.border_muted))
                .child(tail(s, ed, k));
    }
    out
}

/// Runs the selected step for real, after the results of the ones before it, so what it made can
/// be seen under it and the next step can use it.
pub(super) fn step_actions(
    s: &App,
    ed: &Editor,
    at: &Loc,
    node: &Node,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let t = &s.wf_test;
    let nested = !at.place.is_empty();
    let go = at.clone();
    let button = if t.running.is_some() {
        Button::new("Stop")
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Small)
            .on_press(|s: &mut App| s.stop_test())
            .build(k)
            .key("wfg-step-stop")
    } else {
        Button::new("Execute step")
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut App| s.run_step(&go))
            .build(k)
            .key("wfg-step-run")
            .help(if nested {
                "Runs the steps before this one and the step that holds it as far as this one, for real. Steps after it are not run, so ones not finished yet do not stop it."
            } else {
                "Runs this step for real after the results of the steps before it. Ones that have not run yet run first; ones that did are not run again."
            })
    };
    let before = at.clone();
    let mut out = col()
        .w_full()
        .gap(6.0)
        .child(row().gap(8.0).center_y().child(button).children(
            (t.running.is_none()).then(|| {
                small("Run what comes before", ButtonVariant::Outline)
                    .on_press(move |s: &mut App| s.run_before(&before))
                    .build(k)
                    .key("wfg-step-before")
                    .help("Runs the steps before this one, for real, so what they made is there to use. This step is not run, so it can still be unfinished.")
            }),
        ))
        .child(row().gap(8.0).center_y().children(
            t.memos.as_ref().filter(|m| m.len() > 0).map(|_| {
                small("Forget results", ButtonVariant::Ghost)
                    .on_press(|s: &mut App| s.forget_step_results())
                    .build(k)
                    .key("wfg-step-forget")
                    .help("The next step run starts again from the first step")
            }),
        ));
    if let Some(why) = &t.notice {
        out = out.child(
            text(why.clone())
                .font(k.ty.caption())
                .color(k.c.warning.icon)
                .wrap(),
        );
    }
    out.child(discover(s, ed, at, node, k, layer))
}

/// Finding the fields of a step's result: a model of the person's choice looks at the result the
/// step made when it was tried, and what it finds is offered by name after the step.
fn discover(s: &App, _ed: &Editor, at: &Loc, node: &Node, k: &Kit, layer: &mut Vec<El>) -> El {
    use super::model_picker::ModelPicker;
    let c = &k.c;
    let m = &s.wf_mapper;
    let go = at.clone();
    let picker = ModelPicker::new("wf-mapper-model", s.providers.groups())
        .current(
            m.model.clone(),
            m.model.as_ref().map(|x| s.providers.model_name(x)),
        )
        .placeholder("Same model as the agent".to_owned())
        .label("Model that looks at the result")
        .clearable(true)
        .on_open(|s: &mut App| s.models_opened())
        .build(
            k,
            layer,
            &m.picker,
            |s: &mut App| &mut s.wf_mapper.picker,
            |s: &mut App, v| s.wf_mapper.model = v,
        )
        .key("wf-mapper-model");
    let mut out = col()
        .w_full()
        .gap(6.0)
        .child(
            text("Fields of the result")
                .font(k.ty.small_medium)
                .color(c.text_muted),
        )
        .child(picker)
        .child(
            row().child(
                small(
                    if m.running {
                        "Looking…"
                    } else {
                        "Discover fields"
                    },
                    ButtonVariant::Outline,
                )
                .disabled(m.running)
                .on_press(move |s: &mut App| s.discover_fields(&go))
                .build(k)
                .key("wfg-step-discover")
                .help("Runs this step first if it has not been run, then a model looks at what it made and lists its fields, which later boxes offer by name"),
            ),
        );
    if !node.found.is_empty() {
        let list: Vec<String> = node
            .found
            .iter()
            .map(|f| format!("{} ({})", f.name, f.kind.label()))
            .collect();
        out = out.child(
            text(format!("Found: {}", list.join(", ")))
                .font(k.ty.caption())
                .color(c.text_faint)
                .wrap(),
        );
    }
    if let Some(why) = &m.notice {
        out = out.child(
            text(why.clone())
                .font(k.ty.caption())
                .color(c.text_muted)
                .wrap(),
        );
    }
    out
}

/// What starts the workflow: you or an agent, a schedule, or a message. It takes effect when
/// published.
fn trigger_form(s: &App, ed: &Editor, k: &Kit, layer: &mut Vec<El>) -> El {
    use crate::workflow::definition::{Heard, MESSAGE_CHANNELS, Senders};
    let c = &k.c;
    let t = &ed.trigger;
    let kinds = [
        TriggerKind::Manual,
        TriggerKind::Schedule,
        TriggerKind::Message,
    ];
    let mut out = col()
        .w_full()
        .gap(14.0)
        .child(
            row().child(
                small("Workflow settings", ButtonVariant::Ghost)
                    .on_press(|s: &mut App| s.select_step(None))
                    .build(k)
                    .key("wfg-settings"),
            ),
        )
        .child(text("Trigger").font(k.ty.ui_medium).color(c.text_base));
    if t.kind == TriggerKind::Newer {
        return out.child(
            text("A newer Oido made this trigger. It is kept as it is; update Oido to change or publish it, or press Manual to replace it.")
                .font(k.ty.caption())
                .color(c.text_muted)
                .wrap(),
        ).child(
            row().child(
                small("Manual", ButtonVariant::Outline)
                    .on_press(|s: &mut App| s.editor_set_trigger(TriggerKind::Manual))
                    .build(k)
                    .key("wfe-trigger-manual"),
            ),
        );
    }
    out = out
        .child(
            SegmentedControl::new(
                &["Manual", "Schedule", "Message"],
                kinds.iter().position(|x| *x == t.kind),
            )
            .label("Trigger")
            .fit()
            .on_pick(move |s: &mut App, i, _| s.editor_set_trigger(kinds[i]))
            .build(k)
            .key("wfe-trigger"),
        )
        .child(
            text(match t.kind {
                TriggerKind::Schedule => "Runs by itself while Oido is open, once the workflow is published. A test run ignores the schedule.",
                TriggerKind::Message => "Runs when a channel hears a message that fits, while Oido is open and the workflow is published.",
                _ => "Starts when you or an agent run the published workflow.",
            })
            .font(k.ty.caption())
            .color(c.text_muted)
            .wrap(),
        );
    if t.kind == TriggerKind::Schedule {
        out = out.child(super::schedules::timing_fields(
            &t.timing,
            "trigger-",
            k,
            |s: &mut App| s.trigger_timing(),
        ));
    }
    if t.kind == TriggerKind::Message {
        let m = &t.message;
        let channels: Vec<&str> = MESSAGE_CHANNELS.iter().map(|c| title_of(c)).collect();
        let labelled = |label: &str, el: El| {
            col()
                .gap(4.0)
                .child(text(label.to_owned()).font(k.ty.small).color(c.text_muted))
                .child(el)
        };
        out = out.child(labelled(
            "Channel",
            pick(
                "wfe-trigger-channel".into(),
                Menu::TriggerChannel,
                &channels,
                Some(title_of(&m.channel)),
                "Choose",
                true,
                s,
                k,
                layer,
                |s, picked| {
                    if let Some(kind) = crate::channels::Kind::ALL
                        .into_iter()
                        .find(|k| k.title() == picked)
                    {
                        s.editor_message_trigger(|m| m.channel = kind.as_str().to_owned());
                    }
                },
            ),
        ));
        let agents: Vec<(String, String)> = ed
            .agents
            .iter()
            .filter_map(|id| Some((id.clone(), s.roster.agent_ref(id)?.name.clone())))
            .collect();
        let owned: Vec<String> = agents.iter().map(|(_, n)| n.clone()).collect();
        let names: Vec<&str> = owned.iter().map(String::as_str).collect();
        let current = agents
            .iter()
            .position(|(id, _)| *id == m.agent)
            .map(|i| names[i]);
        out = out.child(labelled(
            "Runs as",
            pick(
                "wfe-trigger-agent".into(),
                Menu::TriggerAgent,
                &names,
                current,
                "Add an agent to the workflow first",
                true,
                s,
                k,
                layer,
                move |s, picked| {
                    if let Some((id, _)) = agents.iter().find(|(_, n)| n == picked) {
                        let id = id.clone();
                        s.editor_message_trigger(|m| m.agent = id);
                    }
                },
            ),
        ));
        let froms = [
            (Senders::Trusted, "You (the trusted person)"),
            (Senders::Paired, "Anyone paired"),
            (Senders::Anyone, "Anyone at all"),
        ];
        let labels: Vec<&str> = froms.iter().map(|(_, l)| *l).collect();
        out = out.child(labelled(
            "From",
            pick(
                "wfe-trigger-from".into(),
                Menu::TriggerFrom,
                &labels,
                froms.iter().find(|(f, _)| *f == m.from).map(|(_, l)| *l),
                "Choose",
                true,
                s,
                k,
                layer,
                move |s, picked| {
                    if let Some((f, _)) = froms.iter().find(|(_, l)| *l == picked) {
                        let f = *f;
                        s.editor_message_trigger(|m| m.from = f);
                    }
                },
            ),
        ));
        if m.from == Senders::Anyone {
            out = out.child(
                text("Strangers can start it. What they write counts as outside text, so a step that acts on it waits for your go-ahead.")
                    .font(k.ty.caption())
                    .color(c.warning.icon)
                    .wrap(),
            );
        }
        let heards = [
            (Heard::ToBot, "Messages to the bot"),
            (Heard::All, "Everything the channel sees"),
        ];
        let labels: Vec<&str> = heards.iter().map(|(_, l)| *l).collect();
        out = out.child(labelled(
            "Hears",
            pick(
                "wfe-trigger-heard".into(),
                Menu::TriggerHeard,
                &labels,
                heards.iter().find(|(h, _)| *h == m.heard).map(|(_, l)| *l),
                "Choose",
                true,
                s,
                k,
                layer,
                move |s, picked| {
                    if let Some((h, _)) = heards.iter().find(|(_, l)| *l == picked) {
                        let h = *h;
                        s.editor_message_trigger(|m| m.heard = h);
                    }
                },
            ),
        ));
        out = out
            .child(field(
                "Only in these chats, one per line (empty for any)",
                &t.chats,
                "wfe-trigger-chats",
                "Accounts",
                2,
                None,
                k,
                |s: &mut App| s.trigger_chats(),
            ))
            .child(field(
                "Only when (a condition over message; empty for any)",
                &t.when,
                "wfe-trigger-when",
                "message.text.starts_with(\"invoice\")",
                1,
                None,
                k,
                |s: &mut App| s.trigger_when(),
            ));
        if m.heard == Heard::ToBot {
            let label = "Send the result back as a reply";
            out = out.child(
                row()
                    .center_y()
                    .gap(6.0)
                    .child(
                        Switch::new(m.reply)
                            .label(label)
                            .hide_label()
                            .on_toggle(|s: &mut App| {
                                s.editor_message_trigger(|m| m.reply = !m.reply)
                            })
                            .build(k)
                            .key("wfe-trigger-reply"),
                    )
                    .child(text(label).font(k.ty.small).color(c.text_muted)),
            );
            if m.chats.is_empty() && t.chats.text.trim().is_empty() && t.when.text.trim().is_empty()
            {
                out = out.child(
                    text(format!(
                        "Every message to the bot on {} from {} will run this instead of reaching the chat.",
                        title_of(&m.channel),
                        match m.from {
                            Senders::Trusted => "you",
                            Senders::Paired => "a paired person",
                            Senders::Anyone => "anyone",
                        }
                    ))
                    .font(k.ty.caption())
                    .color(c.warning.icon)
                    .wrap(),
                );
            }
        }
        if m.heard == Heard::All {
            out = out.child(
                text("It only watches: messages to the bot still reach the chat, and a run sends no reply.")
                    .font(k.ty.caption())
                    .color(c.text_muted)
                    .wrap(),
            );
        }
        let others = s.listening_on(&m.channel, ed.workflow.as_deref());
        if !others.is_empty() {
            out = out.child(
                text(format!(
                    "Also listening on {}: {}. A message that fits more than one starts only the one published first.",
                    title_of(&m.channel),
                    others.join(", ")
                ))
                .font(k.ty.caption())
                .color(c.warning.icon)
                .wrap(),
            );
        }
        out = out.child(field(
            "A message to test with (Execute workflow reads it as message.text)",
            &s.wf_test.message,
            "wfe-test-message",
            "invoice 42 from Acme",
            1,
            None,
            k,
            |s: &mut App| &mut s.wf_test.message,
        ));
    }
    if matches!(t.kind, TriggerKind::Schedule | TriggerKind::Message) {
        let names: Vec<String> = ed
            .inputs
            .iter()
            .map(|r| r.name.text.trim().to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        if !names.is_empty() {
            out = out.child(
                text("What each run is given")
                    .font(k.ty.small)
                    .color(c.text_muted),
            );
        }
        for name in names {
            let blank = TextEdit::new("");
            let edit = t.inputs.get(&name).unwrap_or(&blank);
            let n = name.clone();
            out = out.child(super::schedules::input(
                &name,
                edit,
                &format!("trigger-input-{name}"),
                "",
                k,
                move |s: &mut App| s.trigger_input(&n),
            ));
        }
    }
    out
}

/// A channel's name in words.
fn title_of(channel: &str) -> &'static str {
    crate::channels::Kind::ALL
        .into_iter()
        .find(|k| k.as_str() == channel)
        .map_or("the channel", |k| k.title())
}

/// Runs the workflow as it stands, for real, and shows each step as it went.
fn test_run(s: &App, ed: &Editor, k: &Kit) -> El {
    let c = &k.c;
    let t = &s.wf_test;
    let running = t.running.is_some();
    let mut out = col()
        .key("wfe-test")
        .w_full()
        .gap(8.0)
        .padding(12.0)
        .radius(k.radius.md)
        .border(1.0, c.border_muted)
        .child(text("Test run").font(k.ty.ui_medium).color(c.text_base))
        .child(
            text("A test runs the steps for real: commands run, files change, messages go out. Nothing is saved.")
                .font(k.ty.caption())
                .color(c.text_muted)
                .wrap(),
        );
    if ed.inputs.iter().any(|r| !r.name.text.trim().is_empty()) {
        out = out.child(field(
            "What to give it, one per line: name = value",
            &t.inputs,
            "wfe-test-inputs",
            "folder = notes",
            2,
            None,
            k,
            |s: &mut App| &mut s.wf_test.inputs,
        ));
    }
    let button = if running {
        Button::new("Stop")
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Small)
            .on_press(|s: &mut App| s.stop_test())
            .build(k)
            .key("wfe-test-stop")
    } else {
        Button::new("Run the test")
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Small)
            .on_press(|s: &mut App| s.test_editor())
            .build(k)
            .key("wfe-test-run")
    };
    let mut buttons = row().gap(8.0).child(button);
    if ed.script.is_some() && !running {
        buttons = buttons.child(
            Button::new("Dry run")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .help("Calls that only read run for real; each one that would change something asks first")
                .on_press(|s: &mut App| s.dry_run_editor())
                .build(k)
                .key("wfe-test-dry"),
        );
    }
    out = out.child(buttons).children(dry_question(s, k));
    let at = crate::guard::ask::Where::Workflow(
        ed.workflow
            .clone()
            .unwrap_or_else(|| crate::flow_editor::TEST_CARD.to_owned()),
    );
    out = out.children(super::guard::waiting(s, &at, k));
    if let Some(why) = &t.notice {
        out = out.child(
            text(why.clone())
                .font(k.ty.caption())
                .color(c.warning.icon)
                .wrap(),
        );
    }
    if let Some(r) = &t.result {
        use crate::workflow::engine::Ending;
        let (words, failure) = match &r.ending {
            Ending::Succeeded => ("It worked.".to_owned(), None),
            Ending::Stopped => ("You stopped it.".to_owned(), None),
            Ending::Waiting { prompt, .. } => (
                format!(
                    "It reached a wait ({prompt}). A test does not wait for an answer, so it stops here."
                ),
                None,
            ),
            Ending::Failed { step, error } => (
                "It failed.".to_owned(),
                Some(format!("Failed at {step}: {error}")),
            ),
        };
        out = out
            .child(text(words).font(k.ty.small).color(c.text_base))
            .child(super::workflows::step_log(
                &r.steps,
                failure,
                "wfe-test-log",
                k,
            ));
    }
    out
}

/// A dry run's question about the call it is about to make: run it, or skip it with a result.
fn dry_question(s: &App, k: &Kit) -> Option<El> {
    let ask = s.wf_dry.as_ref()?;
    let c = &k.c;
    Some(
        col()
            .key("wfe-dry")
            .w_full()
            .gap(8.0)
            .padding(10.0)
            .radius(k.radius.md)
            .border(1.0, c.warning.icon)
            .child(
                text(format!("The script wants to call {}", ask.tool))
                    .font(k.ty.small)
                    .color(c.text_base),
            )
            .child(
                text(crate::runs::clip(&ask.args, 300).0)
                    .font(k.ty.mono)
                    .color(c.text_muted)
                    .wrap()
                    .selectable(true),
            )
            .child(field(
                "If skipped, it gives back",
                &ask.made_up,
                "wfe-dry-made-up",
                "JSON or text",
                1,
                None,
                k,
                |s: &mut App| s.dry_text(),
            ))
            .child(
                row()
                    .gap(8.0)
                    .child(
                        small("Run it", ButtonVariant::Outline)
                            .on_press(|s: &mut App| s.dry_answer(true))
                            .build(k)
                            .key("wfe-dry-run"),
                    )
                    .child(
                        small("Skip", ButtonVariant::Ghost)
                            .on_press(|s: &mut App| s.dry_answer(false))
                            .build(k)
                            .key("wfe-dry-skip"),
                    ),
            ),
    )
}

fn small(label: &str, variant: ButtonVariant) -> Button {
    Button::new(label.to_owned())
        .variant(variant)
        .control_size(ControlSize::Small)
}

/// A labelled text box, `lines` tall, with a list of names to put into it when there are some.
#[allow(clippy::too_many_arguments)]
fn field(
    label: &str,
    edit: &TextEdit,
    key: &str,
    hint: &str,
    lines: usize,
    names: Option<El>,
    k: &Kit,
    f: impl for<'a> Fn(&'a mut App) -> &'a mut TextEdit + 'static,
) -> El {
    field_with(label, edit, key, hint, lines, names, None, k, f)
}

/// The list that finishes the name being typed in a box, under it, while the box has the caret.
fn finishing(s: &App, c: &Complete, edit: &TextEdit, k: &Kit, layer: &mut Vec<El>) {
    if !edit.focused {
        return;
    }
    let Some(found) = s.wf_completion(c, edit) else {
        return;
    };
    let active = s.wf_suggest.active.min(found.options.len() - 1);
    let c = c.clone();
    PopupList::new(format!("{}-finish", c.anchor), c.anchor.clone())
        .anchored(c.anchor.clone(), Side::Bottom, Align::Start, 4.0)
        .width(320.0)
        .max_height(240.0)
        .items(
            found
                .options
                .iter()
                .map(|o| PopupItem::new(o.clone(), o.clone())),
        )
        .active(Some(active))
        .label("Names".to_owned())
        .on_choose(move |s: &mut App, id, _| s.editor_complete(&c, id))
        .on_close(|_: &mut App| {})
        .build(k, layer);
}

/// What a box does with a key before its editor does; true when it took the key.
type KeyHook = Box<dyn Fn(&mut App, &rune::KeyEvent) -> bool>;

/// The key hook of a box that finishes the names typed in it, when it is given what it may name.
fn completes(complete: Option<Complete>) -> Option<KeyHook> {
    complete.map(|c| {
        Box::new(move |s: &mut App, key: &rune::KeyEvent| s.wf_complete_key(&c, key)) as KeyHook
    })
}

/// [`field`] that also hears keys first, as a box that finishes names does (see [`completes`]).
#[allow(clippy::too_many_arguments)]
fn field_with(
    label: &str,
    edit: &TextEdit,
    key: &str,
    hint: &str,
    lines: usize,
    names: Option<El>,
    keys: Option<KeyHook>,
    k: &Kit,
    f: impl for<'a> Fn(&'a mut App) -> &'a mut TextEdit + 'static,
) -> El {
    let c = &k.c;
    let style = crate::theme::ty::field(k);
    let mut head = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(text(label.to_owned()).font(k.ty.small).color(c.text_muted))
        .child(el().grow(1.0));
    if let Some(names) = names {
        head = head.child(names);
    }
    col().w_full().gap(4.0).child(head).child(
        col()
            .w_full()
            .px(12.0)
            .py(8.0)
            .min_h(lines as f32 * 22.0 + 16.0)
            .radius(k.radius.md)
            .border(
                1.0,
                if edit.focused {
                    c.border_strong
                } else {
                    c.border_base
                },
            )
            .child({
                let input = text_input(edit, style)
                    .key(key.to_owned())
                    .w_full()
                    .color(c.text_base)
                    .placeholder(hint.to_owned(), c.text_faint)
                    .caret(c.text_base, k.selection())
                    .label(label.to_owned())
                    .on_edit(f);
                match keys {
                    Some(hook) => input.on_input_key(move |s: &mut App, key, _| hook(s, key)),
                    None => input,
                }
            }),
    )
}

/// A list that opens from a small trigger and gives back the entry chosen.
#[allow(clippy::too_many_arguments)]
pub(super) fn pick<F>(
    key: String,
    menu: Menu,
    options: &[&str],
    current: Option<&str>,
    placeholder: &str,
    field_look: bool,
    s: &App,
    k: &Kit,
    layer: &mut Vec<El>,
    choose: F,
) -> El
where
    F: Fn(&mut App, &str) + Clone + 'static,
{
    let open = s.wf_menu.as_ref() == Some(&menu);
    let toggle = menu.clone();
    Select::new(key, options)
        .current(current)
        .placeholder(placeholder.to_owned())
        .label(placeholder.to_owned())
        .appearance(if field_look {
            SelectAppearance::Field
        } else {
            SelectAppearance::Inline
        })
        .open(open)
        .on_toggle(move |s: &mut App| s.toggle_menu(&toggle))
        .on_close(|s: &mut App| s.wf_menu = None)
        .on_choose(move |s: &mut App, name: &str, _| choose(s, name))
        .build(k, layer)
}

/// The list of kinds of step to add, in two sections: what most workflows are made of, and the rest.
pub(super) fn add_menu<F>(
    key: String,
    menu: Menu,
    placeholder: &str,
    s: &App,
    k: &Kit,
    layer: &mut Vec<El>,
    choose: F,
) -> El
where
    F: Fn(&mut App, &str) + Clone + 'static,
{
    let options: Vec<(&str, &str)> = KINDS.iter().map(|x| (x.group, x.label)).collect();
    let hints: Vec<Option<&str>> = KINDS.iter().map(|x| Some(x.hint)).collect();
    let toggle = menu.clone();
    Select::grouped(key, &options)
        .details(&hints)
        .placeholder(placeholder.to_owned())
        .label(placeholder.to_owned())
        .appearance(SelectAppearance::Inline)
        .open(s.wf_menu.as_ref() == Some(&menu))
        .on_toggle(move |s: &mut App| s.toggle_menu(&toggle))
        .on_close(|s: &mut App| s.wf_menu = None)
        .on_choose(move |s: &mut App, name: &str, _| choose(s, name))
        .build(k, layer)
}

/// The agents that may run it, and with two or more, which one a run or test from here uses.
fn agent_row(s: &App, ed: &Editor, k: &Kit, layer: &mut Vec<El>) -> El {
    let items: Vec<Item> = s
        .roster
        .all()
        .map(|a| Item {
            name: a.id.clone(),
            label: a.name.clone(),
            description: a.description.clone(),
            group: String::new(),
        })
        .collect();
    let chosen: Vec<String> = ed
        .agents
        .iter()
        .filter(|id| items.iter().any(|i| &i.name == *id))
        .cloned()
        .collect();
    let mut out = col()
        .w_full()
        .gap(4.0)
        .child(text("Agents").font(k.ty.small).color(k.c.text_muted))
        .child(
            text("The agents that may run it, each with its own model, tools and folder. None until you choose.")
                .font(k.ty.caption())
                .color(k.c.text_faint)
                .wrap(),
        )
        .child(super::multi_picker::build(
            s,
            k,
            layer,
            super::multi_picker::Spec {
                key: "wfe-agents",
                title: "Agents",
                placeholder: "Choose agents",
                noun: ("agent", "agents"),
                none: "There is no agent yet.",
                items,
                chosen,
                get: |s| &s.wf_agent_picker,
                edit: |s| &mut s.wf_agent_picker,
                toggle: |s, id| s.toggle_editor_agent(id),
                single: false,
                on_open: None,
            },
        ));
    if let Some(runner) = runner_pick(s, ed, k, layer) {
        out = out.child(runner);
    }
    out
}

/// "Runs as" and a choice of the workflow's agents, when it has more than one.
pub(super) fn runner_pick(s: &App, ed: &Editor, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    if ed.agents.len() < 2 {
        return None;
    }
    let names: Vec<&str> = ed
        .agents
        .iter()
        .filter_map(|id| s.roster.agent_ref(id))
        .map(|a| a.name.as_str())
        .collect();
    let current = s.roster.agent_ref(&ed.runner).map(|a| a.name.as_str());
    Some(
        row()
            .center_y()
            .gap(8.0)
            .child(text("Runs as").font(k.ty.small).color(k.c.text_muted))
            .child(pick(
                "wfe-runner".to_owned(),
                Menu::Runner,
                &names,
                current,
                "Choose an agent",
                true,
                s,
                k,
                layer,
                |s, n| s.choose_runner(n),
            )),
    )
}

fn inputs(s: &App, ed: &Editor, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let mut out = col().key("wfe-inputs").w_full().gap(8.0).child(
        row()
            .w_full()
            .center_y()
            .gap(8.0)
            .child(
                text("Inputs: what a run is given")
                    .font(k.ty.ui_medium)
                    .color(c.text_base),
            )
            .child(el().grow(1.0))
            .child(
                small("Add input", ButtonVariant::Outline)
                    .on_press(|s: &mut App| s.editor_add_input())
                    .build(k)
                    .key("wfe-add-input"),
            ),
    );
    for (i, row_) in ed.inputs.iter().enumerate() {
        let kind = row_.kind;
        let picker = pick(
            format!("wfe-input-kind-{i}"),
            Menu::InputKind(i),
            &INPUT_KINDS,
            Some(kind),
            "Type",
            false,
            s,
            k,
            layer,
            move |s, name| s.editor_set_input_kind(i, name),
        );
        out = out.child(
            col()
                .key(format!("wfe-input-{i}"))
                .w_full()
                .gap(6.0)
                .padding(12.0)
                .radius(k.radius.md)
                .fill(c.layer_01)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(8.0)
                        .child(col().grow(1.0).child(field(
                            "Name",
                            &row_.name,
                            &format!("wfe-input-name-{i}"),
                            "folder",
                            1,
                            None,
                            k,
                            move |s: &mut App| s.editor_text(&Target::InputName(i)),
                        )))
                        .child(picker)
                        .child(
                            small("Remove", ButtonVariant::Ghost)
                                .on_press(move |s: &mut App| s.editor_remove_input(i))
                                .build(k)
                                .key(format!("wfe-input-remove-{i}")),
                        ),
                )
                .child(field(
                    "Value when none is given (empty: it is needed)",
                    &row_.default,
                    &format!("wfe-input-default-{i}"),
                    "",
                    1,
                    None,
                    k,
                    move |s: &mut App| s.editor_text(&Target::InputDefault(i)),
                ))
                .child(field(
                    "What it is",
                    &row_.description,
                    &format!("wfe-input-description-{i}"),
                    "Shown beside the box when running",
                    1,
                    None,
                    k,
                    move |s: &mut App| s.editor_text(&Target::InputDescription(i)),
                )),
        );
    }
    out
}

/// A key for the parts of the step at `at`, the same wherever it is drawn.
fn loc_key(at: &Loc) -> String {
    let mut key = String::new();
    for (a, b) in &at.place {
        key.push_str(&format!("{a}-{b}-"));
    }
    key.push_str(&at.index.to_string());
    key
}

/// The steps of the list at `place`, and a menu to add one more.
fn steps(s: &App, ed: &Editor, place: &Place, k: &Kit, layer: &mut Vec<El>) -> El {
    let list = list_at(ed, place);
    let mut out = col().w_full().gap(8.0);
    for (index, node) in list.iter().enumerate() {
        let at = Loc {
            place: place.clone(),
            index,
        };
        out = out.child(card(s, ed, &at, node, list.len(), true, k, layer));
    }
    // After an If or Switch there is nothing to add: each output goes on in its own list.
    if ed.ends_in_branch(place) {
        return out;
    }
    let target = place.clone();
    let key = format!(
        "wfe-add-{}",
        place
            .iter()
            .map(|(a, b)| format!("{a}-{b}"))
            .collect::<Vec<_>>()
            .join("-")
    );
    out.child(row().child(add_menu(
        key,
        Menu::Add(place.clone()),
        "+ Add a step",
        s,
        k,
        layer,
        move |s, label| s.editor_add(&target, label),
    )))
}

pub(super) fn list_at<'a>(ed: &'a Editor, place: &Place) -> &'a [Node] {
    let mut list: &[Node] = &ed.steps;
    for &(step, block) in place {
        match list.get(step).and_then(|n| n.blocks.get(block)) {
            Some(b) => list = &b.steps,
            None => return &[],
        }
    }
    list
}

#[allow(clippy::too_many_arguments)]
pub(super) fn card(
    s: &App,
    ed: &Editor,
    at: &Loc,
    n: &Node,
    len: usize,
    with_steps: bool,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let key = loc_key(at);
    let up = at.clone();
    let down = at.clone();
    let gone = at.clone();
    let advanced = s.wf_advanced;
    let controls = row()
        .gap(2.0)
        .center_y()
        .child(
            small("Advanced", ButtonVariant::Ghost)
                .on_press(|s: &mut App| s.wf_advanced = !s.wf_advanced)
                .build(k)
                .key(format!("wfe-advanced-{key}")),
        )
        .child(
            small("↑", ButtonVariant::Ghost)
                .disabled(at.index == 0)
                .on_press(move |s: &mut App| s.editor_shift(&up, -1))
                .build(k)
                .key(format!("wfe-up-{key}")),
        )
        .child(
            small("↓", ButtonVariant::Ghost)
                .disabled(at.index + 1 >= len)
                .on_press(move |s: &mut App| s.editor_shift(&down, 1))
                .build(k)
                .key(format!("wfe-down-{key}")),
        )
        .child(
            small("Remove", ButtonVariant::Ghost)
                .on_press(move |s: &mut App| s.editor_remove(&gone))
                .build(k)
                .key(format!("wfe-remove-{key}")),
        );
    let label = text(n.label()).font(k.ty.ui_medium).color(c.text_base);
    let head = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(label)
        .child(el().grow(1.0))
        .child(controls);
    let mut out = col()
        .key(format!("wfe-card-{key}"))
        .w_full()
        .gap(8.0)
        .padding(12.0)
        .radius(k.radius.md)
        .fill(c.layer_01)
        .border(1.0, c.border_muted)
        .child(head);
    // How the steps are named inside is for those who use the results by name.
    if advanced {
        let id_at = at.clone();
        let bind_at = at.clone();
        out = out.child(
            row()
                .w_full()
                .gap(8.0)
                .child(col().grow(1.0).min_w(0.0).child(field(
                    "Id",
                    &n.id,
                    &format!("wfe-id-{key}"),
                    "step-1",
                    1,
                    None,
                    k,
                    move |s: &mut App| s.editor_text(&Target::Id(id_at.clone())),
                )))
                .child(col().grow(1.0).min_w(0.0).child(field(
                    "Keep the result as",
                    &n.bind,
                    &format!("wfe-bind-{key}"),
                    "name",
                    1,
                    None,
                    k,
                    move |s: &mut App| s.editor_text(&Target::Bind(bind_at.clone())),
                ))),
        );
    }

    if n.kind == TOOL {
        // Handing a task to an agent is its own kind of step in the list, so it has no tool to
        // choose.
        if n.tool != crate::tools::DELEGATE {
            out = out.child(tool_field(s, at, n, &key, k, layer));
            if !n.tool.is_empty() {
                let about = crate::tools::shown(&n.tool, &s.mcp.servers).about;
                out = out.children(help_line(&about, k));
            }
        }
        for p in tool_params(s, at, n, &key, k, layer) {
            out = out.child(p);
        }
    }
    for (i, spec) in specs(&n.kind).iter().enumerate() {
        let Some(edit) = n.fields.get(i) else {
            continue;
        };
        if spec.key == "cond" && n.when.is_some() {
            out = out.child(comparison(s, ed, at, n, k, layer));
            continue;
        }
        // Trying a step again, and notes, are kept out of the way until asked for.
        let tucked = match spec.key {
            "notes" => !advanced && edit.text.trim().is_empty(),
            "retries" | "backoff_ms" => n.kind != TRY && !advanced,
            _ => false,
        };
        if tucked {
            continue;
        }
        let box_id = format!("wfe-field-{key}-{i}");
        if n.kind == FLOW && spec.key == "workflow" {
            let mut options = s.flow_choices();
            let typed = edit.text.trim();
            // One it names that is gone, or renamed, still shows.
            if !typed.is_empty() && !options.contains(&typed) {
                options.push(typed);
            }
            let choose = at.clone();
            out = out.child(
                col()
                    .w_full()
                    .gap(4.0)
                    .child(text(spec.label).font(k.ty.small).color(c.text_muted))
                    .child(row().child(pick(
                        box_id,
                        Menu::Flow(at.clone()),
                        &options,
                        Some(typed).filter(|t| !t.is_empty()),
                        "Choose a workflow",
                        true,
                        s,
                        k,
                        layer,
                        move |s, name| s.editor_set_field(&choose, i, name),
                    ))),
            );
            continue;
        }
        let target = Target::Field(at.clone(), i);
        let f_at = at.clone();
        let complete = (spec.refs != Refs::None).then(|| Complete {
            at: at.clone(),
            key: spec.key.to_owned(),
            refs: spec.refs,
            target: target.clone(),
            anchor: box_id.clone(),
        });
        if let Some(c) = &complete {
            finishing(s, c, edit, k, layer);
        }
        out = out.child(field_with(
            spec.label,
            edit,
            &box_id,
            spec.hint,
            spec.lines,
            None,
            completes(complete),
            k,
            move |s: &mut App| s.editor_text(&Target::Field(f_at.clone(), i)),
        ));
        if edit.focused {
            out = out.children(preview_line(s, &edit.text, spec.refs, k));
        }
        if spec.key == "cond" {
            out = out.child(expression_toggle(at, n, k));
        }
        if spec.key == "backoff_ms" && retried_alone(&n.kind) {
            out = out.child(go_on_toggle(
                at,
                n,
                "Carry on without its result if it still fails",
                k,
            ));
        }
    }
    if n.takes_reply() {
        out = out.children(reply_fields(at, n, &key, s, k, layer));
    }
    if n.kind == FOR_EACH || n.kind == PARALLEL {
        let label = if n.kind == FOR_EACH {
            "Carry on when a round fails"
        } else {
            "Carry on when a branch fails"
        };
        out = out.child(go_on_toggle(at, n, label, k));
    }
    if n.kind == SWITCH {
        let on = n.all;
        let flip = at.clone();
        let label = "Run every case that matches, not only the first";
        out = out.child(
            col()
                .w_full()
                .gap(4.0)
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .child(
                            Switch::new(on)
                                .label(label)
                                .hide_label()
                                .on_toggle(move |s: &mut App| s.editor_toggle_all(&flip))
                                .build(k),
                        )
                        .child(text(label).font(k.ty.small).color(c.text_muted)),
                )
                .children(help_line(
                    "Each case is compared with the value above. To test different conditions, switch on true and write a condition in each case, such as score > 50.",
                    k,
                )),
        );
    }
    for (b, block) in n.blocks.iter().enumerate() {
        out = out.child(inside(s, ed, at, b, block, with_steps, k, layer));
    }
    if n.kind == PARALLEL {
        let branch_at = at.clone();
        out = out.child(
            row().child(
                small("Add a branch", ButtonVariant::Outline)
                    .on_press(move |s: &mut App| s.editor_add_branch(&branch_at))
                    .build(k)
                    .key(format!("wfe-add-branch-{key}")),
            ),
        );
    }
    if n.kind == SWITCH {
        let case_at = at.clone();
        out = out.child(
            row().child(
                small("Add a case", ButtonVariant::Outline)
                    .on_press(move |s: &mut App| s.editor_add_case(&case_at))
                    .build(k)
                    .key(format!("wfe-add-case-{key}")),
            ),
        );
    }
    out
}

/// The tool a step uses, chosen from the same searchable list an agent's tools are.
/// What the box being typed in gives with the results of the last try, under it.
fn preview_line(s: &App, src: &str, refs: Refs, k: &Kit) -> Option<El> {
    let (words, color) = match s.preview(src, refs)? {
        Ok(v) => (
            format!("Gives: {}", crate::runs::clip(&v, 300).0),
            k.c.text_muted,
        ),
        Err(why) => (format!("Cannot work it out yet: {why}"), k.c.warning.icon),
    };
    Some(
        text(words)
            .font(k.ty.caption())
            .color(color)
            .wrap()
            .selectable(true),
    )
}

/// The switch for carrying on when the step, or a round or branch of it, fails.
fn go_on_toggle(at: &Loc, n: &Node, label: &'static str, k: &Kit) -> El {
    let go = at.clone();
    row()
        .center_y()
        .gap(8.0)
        .child(
            Switch::new(n.go_on)
                .label(label)
                .hide_label()
                .on_toggle(move |s: &mut App| s.editor_toggle_go_on(&go))
                .build(k),
        )
        .child(text(label).font(k.ty.small).color(k.c.text_muted))
}

fn tool_field(s: &App, at: &Loc, n: &Node, key: &str, k: &Kit, layer: &mut Vec<El>) -> El {
    use super::multi_picker::{Spec, build};
    use crate::picker::Item;
    let mine = s.wf_tool_step.as_ref() == Some(at);
    let items: Vec<Item> = s
        .step_tools(&n.tool)
        .into_iter()
        .map(|name| {
            let shown = crate::tools::shown(&name, &s.mcp.servers);
            Item {
                name,
                label: shown.label,
                description: shown.about,
                group: shown.group,
            }
        })
        .collect();
    let opened = at.clone();
    build(
        s,
        k,
        layer,
        Spec {
            key: crate::workflow::pause::intern(&format!("wfe-tool-{key}")),
            title: "Tool",
            placeholder: "Choose a tool",
            noun: ("tool", "tools"),
            none: "No tools to use.",
            items,
            chosen: Some(n.tool.clone())
                .filter(|t| !t.is_empty())
                .into_iter()
                .collect(),
            get: if mine {
                |s| &s.wf_tool_picker
            } else {
                |s| &s.wf_tool_closed
            },
            edit: |s| &mut s.wf_tool_picker,
            toggle: |s, name| s.editor_choose_tool(name),
            single: true,
            on_open: Some(std::rc::Rc::new(move |s: &mut App| {
                s.wf_tool_step = Some(opened.clone());
            })),
        },
    )
}

/// The arguments of a tool step as a form: a box for each, named in words, those the tool needs
/// first and the rest under "Optional".
#[allow(clippy::too_many_arguments)]
fn tool_params(s: &App, at: &Loc, n: &Node, key: &str, k: &Kit, layer: &mut Vec<El>) -> Vec<El> {
    let c = &k.c;
    let mut specs = s
        .step_tool_schema(&n.tool)
        .map(|schema| params_of(&schema))
        .unwrap_or_default();
    // What the step has that its tool does not list is not lost: it shows as it is.
    for (name, p) in &n.params {
        if !specs.iter().any(|x| &x.key == name) {
            specs.push(ParamSpec {
                key: name.clone(),
                label: name.clone(),
                about: String::new(),
                help: String::new(),
                kind: p.kind,
                required: false,
                options: Vec::new(),
                lines: if p.kind == ArgKind::Json { 3 } else { 1 },
            });
        }
    }
    let blank = TextEdit::new("");
    let mut out = Vec::new();
    let mut optional_shown = false;
    for p in specs {
        let given = n.params.get(&p.key);
        let typed = given.map_or("", |g| g.edit.text.as_str());
        // What the tool does not need follows under its own heading, so none is out of sight.
        if !p.required && !optional_shown {
            optional_shown = true;
            out.push(text("Optional").font(k.ty.small_medium).color(c.text_faint));
        }
        let label = p.label.clone();
        let (at_for, name, kind) = (at.clone(), p.key.clone(), p.kind);
        let box_key = format!("wfe-param-{key}-{}", p.key);
        let item = if !p.options.is_empty() {
            let options: Vec<&str> = p.options.iter().map(String::as_str).collect();
            let choose = (at.clone(), p.key.clone());
            col()
                .w_full()
                .gap(4.0)
                .child(text(label).font(k.ty.small).color(c.text_muted))
                .children(help_line(&p.help, k))
                .child(row().child(pick(
                    box_key,
                    Menu::Param(at.clone(), p.key.clone()),
                    &options,
                    Some(typed).filter(|t| !t.is_empty()),
                    "Choose",
                    true,
                    s,
                    k,
                    layer,
                    move |s, label| s.editor_set_param(&choose.0, &choose.1, ArgKind::Text, label),
                )))
        } else if p.kind == ArgKind::Flag {
            let on = typed.trim() == "true";
            let switch = row()
                .center_y()
                .gap(8.0)
                .child(
                    Switch::new(on)
                        .label(label.clone())
                        .hide_label()
                        .on_toggle(move |s: &mut App| {
                            s.editor_set_param(
                                &at_for,
                                &name,
                                ArgKind::Flag,
                                if on { "false" } else { "true" },
                            );
                        })
                        .build(k),
                )
                .child(text(label).font(k.ty.small).color(c.text_muted));
            col()
                .w_full()
                .gap(4.0)
                .child(switch)
                .children(help_line(&p.help, k))
        } else {
            let target = Target::Param(at.clone(), p.key.clone(), kind);
            let complete = (kind == ArgKind::Text).then(|| Complete {
                at: at.clone(),
                key: p.key.clone(),
                refs: Refs::Braces,
                target: target.clone(),
                anchor: box_key.clone(),
            });
            if let Some(c) = &complete {
                finishing(s, c, given.map_or(&blank, |g| &g.edit), k, layer);
            }
            col()
                .w_full()
                .gap(4.0)
                .child(field_with(
                    &label,
                    given.map_or(&blank, |g| &g.edit),
                    &box_key,
                    &p.about,
                    p.lines,
                    None,
                    completes(complete),
                    k,
                    move |s: &mut App| {
                        s.editor_text(&Target::Param(at_for.clone(), name.clone(), kind))
                    },
                ))
                .children(
                    given
                        .filter(|g| g.edit.focused)
                        .and_then(|g| preview_line(s, &g.edit.text, Refs::Braces, k)),
                )
                .children(help_line(&p.help, k))
        };
        out.push(item);
    }
    out
}

/// The fields an AI step answers with: none is plain text, some is an object of those fields that
/// later steps can read as `name.field`, in a condition, a switch or a loop.
fn reply_fields(at: &Loc, n: &Node, key: &str, s: &App, k: &Kit, layer: &mut Vec<El>) -> Vec<El> {
    let c = &k.c;
    let mut out = vec![
        text("Answer as fields")
            .font(k.ty.small_medium)
            .color(c.text_muted),
    ];
    out.extend(help_line(
        if n.kind == GENERATE {
            "Leave empty for plain text. With fields the AI must answer in this shape, and is asked again if it does not, so later steps can use result.field."
        } else {
            "Leave empty for plain text. With fields the agent is asked to end its answer with them; if it does not, they are taken out of its answer, so later steps can use result.field."
        },
        k,
    ));
    let labels: Vec<&str> = FieldKind::ALL.iter().map(|f| f.label()).collect();
    for (i, row_) in n.reply.iter().enumerate() {
        let (pick_at, rm_at) = (at.clone(), at.clone());
        let picker = pick(
            format!("wfe-reply-kind-{key}-{i}"),
            Menu::ReplyKind(at.clone(), i),
            &labels,
            Some(row_.kind.label()),
            "Type",
            false,
            s,
            k,
            layer,
            move |s, label| s.editor_set_reply_kind(&pick_at, i, label),
        );
        let name_at = at.clone();
        out.push(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(col().grow(1.0).child(field(
                    "Field name",
                    &row_.name,
                    &format!("wfe-reply-{key}-{i}"),
                    "score",
                    1,
                    None,
                    k,
                    move |s: &mut App| s.editor_text(&Target::Reply(name_at.clone(), i)),
                )))
                .child(row().pt(18.0).child(picker))
                .child(
                    row().pt(18.0).child(
                        small("Remove", ButtonVariant::Ghost)
                            .on_press(move |s: &mut App| s.editor_remove_reply(&rm_at, i))
                            .build(k)
                            .key(format!("wfe-reply-remove-{key}-{i}")),
                    ),
                ),
        );
        let (opts_at, flip_at) = (at.clone(), at.clone());
        let label = "Optional";
        out.push(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .children((row_.kind == FieldKind::Choice).then(|| {
                    col().grow(1.0).child(field(
                        "Options, apart by commas",
                        &row_.options,
                        &format!("wfe-reply-options-{key}-{i}"),
                        "low, normal, urgent",
                        1,
                        None,
                        k,
                        move |s: &mut App| s.editor_text(&Target::ReplyOptions(opts_at.clone(), i)),
                    ))
                }))
                .child(
                    row()
                        .center_y()
                        .gap(6.0)
                        .pt(if row_.kind == FieldKind::Choice {
                            18.0
                        } else {
                            0.0
                        })
                        .child(
                            Switch::new(row_.optional)
                                .label(label)
                                .hide_label()
                                .on_toggle(move |s: &mut App| {
                                    s.editor_toggle_reply_optional(&flip_at, i)
                                })
                                .build(k)
                                .key(format!("wfe-reply-optional-{key}-{i}")),
                        )
                        .child(text(label).font(k.ty.small).color(c.text_muted)),
                ),
        );
    }
    let add_at = at.clone();
    out.push(
        row().child(
            small("Add a field", ButtonVariant::Outline)
                .on_press(move |s: &mut App| s.editor_add_reply(&add_at))
                .build(k)
                .key(format!("wfe-add-reply-{key}")),
        ),
    );
    out
}

/// What a tool's argument is for, in small type under its name; nothing when it says nothing.
fn help_line(help: &str, k: &Kit) -> Option<El> {
    (!help.is_empty()).then(|| {
        text(help.to_owned())
            .font(k.ty.caption())
            .color(k.c.text_faint)
            .wrap()
    })
}

/// An `if` or `while` condition as "[result] [is] [value]".
fn comparison(s: &App, ed: &Editor, at: &Loc, n: &Node, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let Some(when) = &n.when else {
        return el();
    };
    let key = loc_key(at);
    let found = ed.results(at, Some("cond"));
    let labels: Vec<&str> = found.iter().map(|f| f.label.as_str()).collect();
    // What is chosen shows in words when it is one of the results, else as it was written.
    let current = found
        .iter()
        .find(|f| ed.named(&f.source).as_deref() == Some(when.left.as_str()))
        .map(|f| f.label.as_str())
        .or(Some(when.left.as_str()).filter(|l| !l.is_empty()));
    let (left_at, op_at) = (at.clone(), at.clone());
    let ops: Vec<&str> = cond::OPS.iter().map(|o| o.label()).collect();
    let mut line = col()
        .w_full()
        .gap(8.0)
        .child(
            text(if n.kind == WHILE {
                "Repeat while"
            } else {
                "Check whether"
            })
            .font(k.ty.small)
            .color(c.text_muted),
        )
        .child(row().w_full().child(pick(
            format!("wfe-left-{key}"),
            Menu::Left(at.clone()),
            &labels,
            current,
            "Choose a result",
            true,
            s,
            k,
            layer,
            move |s, label| s.editor_set_left(&left_at, label),
        )))
        .child(row().w_full().child(pick(
            format!("wfe-compare-{key}"),
            Menu::Compare(at.clone()),
            &ops,
            Some(when.op.label()),
            "How",
            true,
            s,
            k,
            layer,
            move |s, label| s.editor_set_compare(&op_at, label),
        )));
    if when.op.takes_value() {
        let right_at = at.clone();
        line = line.child(field(
            "Value",
            &when.right,
            &format!("wfe-right-{key}"),
            "pdf",
            1,
            None,
            k,
            move |s: &mut App| s.editor_text(&Target::Right(right_at.clone())),
        ));
    }
    line.child(expression_toggle(at, n, k))
}

/// The button that changes a condition between its parts and the expression it stands for. An
/// expression that is not of the parts' shape has none to go back to.
fn expression_toggle(at: &Loc, n: &Node, k: &Kit) -> El {
    let parts = n.when.is_some();
    let src = n.condition_text();
    if !parts && cond::parse(&src).is_none() && !src.trim().is_empty() {
        return el();
    }
    let at = at.clone();
    let key = loc_key(&at);
    row().child(
        small(
            if parts {
                "Write it as an expression"
            } else {
                "Use the simple form"
            },
            ButtonVariant::Ghost,
        )
        .on_press(move |s: &mut App| s.editor_toggle_expression(&at))
        .build(k)
        .key(format!("wfe-expression-{key}")),
    )
}

/// One list of steps inside a step, under its heading.
#[allow(clippy::too_many_arguments)]
fn inside(
    s: &App,
    ed: &Editor,
    at: &Loc,
    b: usize,
    block: &Block,
    with_steps: bool,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let key = loc_key(at);
    let mut place = at.place.clone();
    place.push((at.index, b));
    let heading = match block.part {
        Part::Then => text("Then").font(k.ty.small).color(c.text_muted),
        Part::Else => text("Otherwise").font(k.ty.small).color(c.text_muted),
        Part::Default => text("Otherwise").font(k.ty.small).color(c.text_muted),
        Part::Body => text("Each round").font(k.ty.small).color(c.text_muted),
        Part::Try => text("Try").font(k.ty.small).color(c.text_muted),
        Part::Catch => text("If it still fails")
            .font(k.ty.small)
            .color(c.text_muted),
        Part::Case => text("When").font(k.ty.small).color(c.text_muted),
        Part::Branch => text("Branch").font(k.ty.small).color(c.text_muted),
    };
    let mut head = row().w_full().center_y().gap(8.0).child(heading);
    if block.part == Part::Case {
        let when_at = at.clone();
        let rm = at.clone();
        head = head
            .child(col().grow(1.0).child(field(
                "Equals",
                &block.when,
                &format!("wfe-when-{key}-{b}"),
                "\"notes\"",
                1,
                None,
                k,
                move |s: &mut App| s.editor_text(&Target::When(when_at.clone(), b)),
            )))
            .child(
                small("Remove case", ButtonVariant::Ghost)
                    .on_press(move |s: &mut App| s.editor_remove_case(&rm, b))
                    .build(k)
                    .key(format!("wfe-remove-case-{key}-{b}")),
            );
    }
    if block.part == Part::Branch {
        let name_at = at.clone();
        let rm = at.clone();
        head = head
            .child(col().grow(1.0).child(field_with(
                "Name",
                &block.when,
                &format!("wfe-branch-{key}-{b}"),
                "fetch",
                1,
                None,
                // A branch's name is how its result is read, so a space typed in it is an underscore.
                Some({
                    let at = Target::When(name_at.clone(), b);
                    Box::new(move |s: &mut App, key: &rune::KeyEvent| s.editor_name_key(&at, key))
                }),
                k,
                move |s: &mut App| s.editor_text(&Target::When(name_at.clone(), b)),
            )))
            .child(
                small("Remove branch", ButtonVariant::Ghost)
                    .on_press(move |s: &mut App| s.editor_remove_branch(&rm, b))
                    .build(k)
                    .key(format!("wfe-remove-branch-{key}-{b}")),
            );
    }
    let block_el = col()
        .key(format!("wfe-block-{key}-{b}"))
        .w_full()
        .gap(6.0)
        .pl(12.0)
        .child(head);
    // Beside the graph the steps inside are boxes there, so only the heading of the list is here.
    if with_steps {
        block_el.child(steps(s, ed, &place, k, layer))
    } else {
        block_el
    }
}
