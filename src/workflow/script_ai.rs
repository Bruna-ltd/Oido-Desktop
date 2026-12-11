//! The script editor's "Ask AI": a model writes or changes a script from what you ask and what the
//! check found, and its code is checked before it is given back, asked again while it still has
//! problems (see `docs/script-builder.md`).

use serde_json::Value;

use super::script_check::{self, Known, Problem, ToolInfo, Ty};

/// Tries before the code is given back with what is still wrong.
const ATTEMPTS: usize = 3;
/// The most tools listed for the model, so many MCP tools do not crowd out the task.
// ponytail: the first ones listed; pick by relevance to the ask if lists this long matter.
pub(super) const LISTED: usize = 150;

pub const SYSTEM: &str = r#"You write scripts for an automated workflow, in Rhai (not JavaScript). Reply with only the whole script in one ```rhai code block, and nothing else.

How scripts work:
- Tools are functions that take one map: shell(#{ command: "ls" }). An MCP tool is mcp::server::tool(#{ .. }). tool("exact_name", #{ .. }) reaches one whose name has a dash.
- A tool's result is a value: shell gives #{ exit_code, stdout, stderr } and throws when the command fails; read_file, write_file, edit_file, web_fetch and delegate give text.
- generate("instruction", data) has the model write text; data is kept apart from the instruction. decide("question", ["a", "b"], input) picks one option.
- run_flow("Name", #{ .. }) runs another workflow. ask("question") waits for the person to approve (declining throws). wait(seconds) waits.
- inputs.name reads what the run was given. The script's last value is its result.
- Helpers: lines(), trimmed(), split(), parse_json(), to_json(), matches(pattern), quoted(value) for a value put into a shell command.
- Rhai: declare with let; strings in backticks interpolate ${x}; use .len() not .length; closures are |x| x + 1; for x in list { }; try { } catch (e) { }; no ?. or ||-defaults.
- Write names of workflows, tools and team members out in quotes.
Keep what already works; change only what is asked or wrong."#;

/// A tool in a line: how a script calls it, its arguments (a `?` after one that may be left out)
/// and what it is for.
pub(super) fn signature_line(t: &ToolInfo) -> String {
    let call = match t
        .name
        .strip_prefix(crate::mcp::PREFIX)
        .and_then(|r| r.split_once("__"))
    {
        Some((server, tool)) if tool.chars().all(|c| c.is_alphanumeric() || c == '_') => {
            format!("mcp::{server}::{tool}")
        }
        Some(_) => format!("tool({:?}, …)", t.name),
        None => t.name.clone(),
    };
    let required: Vec<&str> = t
        .schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let args = t
        .schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| {
            p.iter()
                .map(|(k, v)| {
                    let opt = if required.contains(&k.as_str()) {
                        ""
                    } else {
                        "?"
                    };
                    format!("{k}{opt}: {}", Ty::of_schema(v).words())
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let what = t.description.lines().next().unwrap_or_default();
    format!("{call}(#{{ {args} }}) — {what}")
}

/// The message for the model: the tools, the inputs, the code, what is wrong and what is asked.
pub fn message(
    code: &str,
    problems: &[Problem],
    asked: &str,
    tools: &[ToolInfo],
    inputs: &[String],
) -> String {
    let mut m = String::from("TOOLS:\n");
    for t in tools.iter().take(LISTED) {
        m.push_str(&signature_line(t));
        m.push('\n');
    }
    if !inputs.is_empty() {
        m.push_str(&format!("\nINPUTS: {}\n", inputs.join(", ")));
    }
    m.push_str(&format!("\nSCRIPT:\n```rhai\n{code}\n```\n"));
    if !problems.is_empty() {
        m.push_str("\nPROBLEMS:\n");
        for p in problems {
            m.push_str(&format!("{p}\n"));
        }
    }
    let asked = asked.trim();
    m.push_str(&format!(
        "\nASKED: {}\n",
        if asked.is_empty() {
            "Fix the problems."
        } else {
            asked
        }
    ));
    m
}

/// The code in a reply: what is in its first code block, or the whole reply.
pub fn read(reply: &str) -> Result<String, String> {
    let code = match reply.split_once("```") {
        Some((_, rest)) => {
            let rest = rest.split_once('\n').map_or(rest, |(lang, body)| {
                if lang.trim().chars().all(char::is_alphanumeric) {
                    body
                } else {
                    rest
                }
            });
            rest.split("```").next().unwrap_or(rest)
        }
        None => reply,
    };
    let code = code.trim_end();
    if code.trim().is_empty() {
        Err("The AI gave back no code.".to_owned())
    } else {
        Ok(format!("{code}\n"))
    }
}

/// Asks `model` for the script, checking each answer and asking again with what is still wrong.
/// The code, and what is still wrong with it, if anything.
pub fn write(
    model: &dyn Fn(&str, &str) -> Result<String, String>,
    code: &str,
    asked: &str,
    known: &Known,
    inputs: &[String],
) -> Result<(String, Vec<Problem>), String> {
    let mut current = code.to_owned();
    let mut problems = script_check::check(code, known).problems;
    let mut asked = asked.to_owned();
    let mut best = None;
    for _ in 0..ATTEMPTS {
        let reply = model(
            SYSTEM,
            &message(&current, &problems, &asked, known.tools, inputs),
        )?;
        current = read(&reply)?;
        problems = script_check::check(&current, known).problems;
        if problems.is_empty() {
            return Ok((current, problems));
        }
        best = Some((current.clone(), problems.clone()));
        asked = "Fix the problems, keeping the rest.".to_owned();
    }
    best.ok_or_else(|| "The AI gave back no code.".to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn tools() -> Vec<ToolInfo> {
        vec![ToolInfo {
            name: "shell".into(),
            description: "Run a command\nmore".into(),
            schema: json!({"properties": {"command": {"type": "string"}, "timeout": {"type": "number"}}, "required": ["command"]}),
        }]
    }

    #[test]
    fn the_message_lists_tools_as_calls_and_says_what_is_wrong_and_asked() {
        let p = vec![Problem {
            line: 2,
            column: 1,
            message: "x is not bound here".into(),
        }];
        let m = message("x", &p, "", &tools(), &["folder".into()]);
        assert!(
            m.contains("shell(#{ command: text, timeout?: number }) — Run a command"),
            "{m}"
        );
        assert!(m.contains("INPUTS: folder") && m.contains("line 2: x is not bound here"));
        assert!(m.contains("ASKED: Fix the problems."));
    }

    #[test]
    fn code_is_read_from_a_fence_or_the_whole_reply() {
        assert_eq!(
            read("Sure:\n```rhai\nlet a = 1;\na\n```\nDone").unwrap(),
            "let a = 1;\na\n"
        );
        assert_eq!(read("```\nx\n```").unwrap(), "x\n");
        assert_eq!(read("let b = 2;").unwrap(), "let b = 2;\n");
        assert!(read("```rhai\n```").is_err());
    }

    #[test]
    fn an_answer_with_problems_is_asked_again_and_the_best_is_kept() {
        let tools = tools();
        let result = |t: &str| script_check::builtin_result(t).unwrap_or(Ty::Any);
        let known = Known {
            tools: &tools,
            result: &result,
            inputs: Ty::Obj(Default::default(), true),
            message: false,
        };
        let asked = RefCell::new(Vec::new());
        let replies = [
            "```rhai\nshell(#{ comand: \"ls\" })\n```",
            "```rhai\nshell(#{ command: \"ls\" }).stdout\n```",
        ];
        let model = |_: &str, m: &str| {
            asked.borrow_mut().push(m.to_owned());
            Ok(replies[asked.borrow().len() - 1].to_owned())
        };
        let (code, left) = write(&model, "", "list files", &known, &[]).unwrap();
        assert_eq!(code, "shell(#{ command: \"ls\" }).stdout\n");
        assert!(left.is_empty());
        let asked = asked.into_inner();
        assert!(asked[0].contains("ASKED: list files"));
        assert!(
            asked[1].contains("comand") && asked[1].contains("Fix the problems, keeping the rest.")
        );
    }
}
