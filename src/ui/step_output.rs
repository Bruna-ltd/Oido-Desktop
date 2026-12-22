//! A workflow step's output drawn for reading, not as the raw text it was saved as: a shell
//! result as its output with the exit code and errors set apart, an object as a table of its
//! fields, a list as a list, Markdown as Markdown, and anything else as plain lines.

use rune::{El, col, row, text};
use rune_kit::{Kit, Markdown, MarkdownStyle};
use serde_json::Value;

/// The output of one step, `limit` bytes of it at most.
pub fn view(output: &str, limit: usize, k: &Kit) -> El {
    if output.trim().is_empty() {
        return text("Nothing came back.")
            .font(k.ty.small)
            .color(k.c.text_muted);
    }
    match serde_json::from_str::<Value>(output) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => value(&v, limit, k),
        _ => prose(output, limit, k),
    }
}

fn cut(s: &str, limit: usize) -> String {
    let (cut, more) = crate::runs::clip(s, limit);
    if more { format!("{cut}…") } else { cut }
}

/// Text in a box in the code font, lines kept.
fn code(s: &str, limit: usize, k: &Kit) -> El {
    col()
        .w_full()
        .padding(8.0)
        .radius(k.radius.sm)
        .fill(k.c.layer_02)
        .child(
            text(cut(s.trim_end(), limit))
                .font(k.ty.mono)
                .color(k.c.text_base)
                .wrap()
                .selectable(true),
        )
}

/// Words: Markdown when they are written in it, else plain lines as they came.
fn prose(s: &str, limit: usize, k: &Kit) -> El {
    let s = cut(s, limit);
    if looks_like_markdown(&s) {
        Markdown::new(s)
            .style(MarkdownStyle::from_kit(k))
            .selectable(true)
            .on_link(|_: &mut crate::app::App, url| crate::browser::open_link(url))
            .build(k)
    } else {
        text(s)
            .font(k.ty.small)
            .color(k.c.text_base)
            .wrap()
            .selectable(true)
    }
}

fn looks_like_markdown(s: &str) -> bool {
    s.contains("```")
        || s.contains("**")
        || s.contains("](")
        || s.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("# ")
                || l.starts_with("## ")
                || l.starts_with("### ")
                || l.starts_with("- ")
                || l.starts_with("* ")
                || l.starts_with("> ")
                || (l.starts_with('|') && l.ends_with('|'))
        })
}

fn value(v: &Value, limit: usize, k: &Kit) -> El {
    match v {
        Value::Object(m) if m.contains_key("stdout") || m.contains_key("exit_code") => {
            shell(m, limit, k)
        }
        Value::Object(m) if !m.is_empty() => {
            let mut out = col().w_full().gap(6.0);
            for (key, v) in m {
                out = out.child(field(key, v, limit, k));
            }
            out
        }
        Value::Array(items) if !items.is_empty() && items.iter().all(scalar) => {
            let mut out = col().w_full().gap(2.0);
            for item in items.iter().take(200) {
                out = out.child(
                    text(format!(
                        "•  {}",
                        cut(&crate::workflow::template::as_text(item), 400)
                    ))
                    .font(k.ty.small)
                    .color(k.c.text_base)
                    .wrap()
                    .selectable(true),
                );
            }
            if items.len() > 200 {
                out = out.child(muted(format!("and {} more", items.len() - 200), k));
            }
            out
        }
        other => code(
            &serde_json::to_string_pretty(other).unwrap_or_default(),
            limit,
            k,
        ),
    }
}

fn scalar(v: &Value) -> bool {
    !matches!(v, Value::Object(_) | Value::Array(_))
}

fn muted(s: String, k: &Kit) -> El {
    text(s).font(k.ty.caption()).color(k.c.text_muted)
}

/// One field of an object: its name over its value.
fn field(key: &str, v: &Value, limit: usize, k: &Kit) -> El {
    let shown = match v {
        Value::String(s) if s.contains('\n') => code(s, limit, k),
        Value::String(s) => text(cut(s, limit))
            .font(k.ty.small)
            .color(k.c.text_base)
            .wrap()
            .selectable(true),
        Value::Null => muted("empty".to_owned(), k),
        v if scalar(v) => text(v.to_string())
            .font(k.ty.small)
            .color(k.c.text_base)
            .selectable(true),
        v => value(v, limit, k),
    };
    col()
        .w_full()
        .gap(2.0)
        .child(muted(key.to_owned(), k))
        .child(shown)
}

/// A command's result: what it printed, what it complained about, and how it ended when badly.
fn shell(m: &serde_json::Map<String, Value>, limit: usize, k: &Kit) -> El {
    let text_of = |key: &str| {
        m.get(key)
            .map(crate::workflow::template::as_text)
            .unwrap_or_default()
    };
    let (stdout, stderr) = (text_of("stdout"), text_of("stderr"));
    let code_no = m.get("exit_code").and_then(Value::as_i64).unwrap_or(0);
    let mut out = col().w_full().gap(6.0);
    if code_no != 0 {
        out = out.child(
            row().child(
                text(format!("Exit code {code_no}"))
                    .font(k.ty.caption())
                    .color(k.c.warning.icon),
            ),
        );
    }
    if !stdout.trim().is_empty() {
        out = out.child(code(&stdout, limit, k));
    }
    if !stderr.trim().is_empty() {
        out = out.child(muted("Errors".to_owned(), k)).child(
            col()
                .w_full()
                .padding(8.0)
                .radius(k.radius.sm)
                .border(1.0, k.c.warning.icon)
                .child(
                    text(cut(stderr.trim_end(), limit))
                        .font(k.ty.mono)
                        .color(k.c.text_base)
                        .wrap()
                        .selectable(true),
                ),
        );
    }
    // Any other fields the tool sent back, as fields.
    for (key, v) in m {
        if !matches!(key.as_str(), "stdout" | "stderr" | "exit_code") {
            out = out.child(field(key, v, limit, k));
        }
    }
    if stdout.trim().is_empty() && stderr.trim().is_empty() && code_no == 0 {
        out = out.child(muted("Ran with no output.".to_owned(), k));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::looks_like_markdown;

    #[test]
    fn markdown_is_told_from_plain_lines() {
        assert!(looks_like_markdown("# Title\nbody"));
        assert!(looks_like_markdown("Total: **12**"));
        assert!(looks_like_markdown("- a\n- b"));
        assert!(looks_like_markdown("| a | b |\n|---|---|"));
        assert!(!looks_like_markdown("a.txt\nb.txt"));
        assert!(!looks_like_markdown("3 - 2 = 1"));
    }
}
