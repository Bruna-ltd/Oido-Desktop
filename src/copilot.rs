//! GitHub Copilot, asked with the sign-in the local `copilot` CLI already saved: its token is the
//! key. Nothing is signed in here; if the CLI is not signed in, the person is told to run it.

use std::io::Read;

use serde_json::{Value, json};

use crate::completion::{Api, Endpoint, Error, Request, Role, Thinking};

/// Where Copilot answers an individual's plan: the model list, `/auto`, and chat on either wire.
/// ponytail: a business or enterprise plan answers at another host (`endpoints.api` of
/// `api.github.com/copilot_internal/user`); resolve it there when such a plan is needed.
pub const BASE: &str = "https://api.individual.githubcopilot.com";
/// The model that lets Copilot pick (its "Fusion" Auto routing). The plan's newest models are only
/// reachable this way: asked for by name, the API refuses them.
pub const AUTO: &str = "auto";
/// What the CLI tells the API it is; the API answers clients it knows.
pub const CLIENT: [(&str, &str); 4] = [
    ("Copilot-Integration-Id", "copilot-developer-cli"),
    ("Editor-Version", "copilot-cli/1.0.129"),
    ("X-GitHub-Api-Version", "2026-08-01"),
    ("Openai-Intent", "conversation-agent"),
];
const NOT_SIGNED_IN: &str = "No GitHub Copilot sign-in found. Run `copilot login` in a terminal, then try again.";

/// The CLI's token for the account it last signed in. It keeps it in the system keyring, under
/// the host and login named in its `config.json`.
pub fn cli_token() -> Result<String, String> {
    let config = dirs::home_dir()
        .map(|h| h.join(".copilot/config.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .ok_or(NOT_SIGNED_IN)?;
    // The file opens with `//` comment lines, which JSON has no room for.
    let json: String = config
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let user = serde_json::from_str::<Value>(&json)
        .ok()
        .and_then(|v| v.get("lastLoggedInUser").cloned())
        .ok_or(NOT_SIGNED_IN)?;
    let field = |k| user.get(k).and_then(Value::as_str).ok_or(NOT_SIGNED_IN);
    let account = format!("{}:{}:github", field("host")?, field("login")?);
    crate::vault::ensure_keyring().map_err(|e| e.to_string())?;
    keyring_core::Entry::new("copilot-cli", &account)
        .and_then(|e| e.get_password())
        .map_err(|_| NOT_SIGNED_IN.to_owned())
}

/// How to send `req`: where, with which headers, and as which request. A named chat model goes to
/// the chat wire as it is. [`AUTO`] first asks `/auto` which model to use, and gets a session
/// token that lets the Responses wire serve it. `/auto` is asked once per call, from the last
/// thing the person said, so a long tool loop can move between models.
pub fn route(
    agent: &ureq::Agent,
    token: &str,
    req: &Request,
) -> Result<(Endpoint, Vec<(&'static str, String)>, Request), Error> {
    let mut headers = vec![("Authorization", format!("Bearer {token}"))];
    headers.extend(CLIENT.iter().map(|&(k, v)| (k, v.to_owned())));
    let endpoint = |api, thinking| Endpoint {
        api,
        base: BASE.to_owned(),
        thinking,
    };
    if req.model != AUTO {
        return Ok((endpoint(Api::OpenAi, Thinking::None), headers, req.clone()));
    }
    let prompt = req
        .turns
        .iter()
        .rev()
        .find(|t| t.role == Role::User)
        .map_or("", |t| t.text.as_str());
    let body = json!({
        "prompt": prompt,
        "has_image": req.turns.iter().any(|t| !t.images.is_empty()),
        "multi_turn": {"routing_intent": "anchor", "turns_since_anchor": 0},
        "hydra_rl_multi_turn": {},
        "fusion": true,
    });
    let mut call = agent.post(&format!("{BASE}/auto")).header("Content-Type", "application/json");
    for (k, v) in &headers {
        call = call.header(*k, v.as_str());
    }
    let mut resp = call.send(body.to_string().as_str()).map_err(|_| Error::Unreachable)?;
    let status = resp.status().as_u16();
    let mut text = String::new();
    let _ = resp.body_mut().as_reader().take(1 << 20).read_to_string(&mut text);
    if !(200..300).contains(&status) {
        return Err(crate::completion::refusal(status, &text));
    }
    let routed: Value = serde_json::from_str(&text).unwrap_or_default();
    let pick = |v: &Value| v.as_str().map(str::to_owned);
    let (Some(session), Some(model)) = (
        pick(&routed["session_token"]),
        pick(&routed["selected_model"]["id"]),
    ) else {
        return Err(Error::Setup(
            "GitHub Copilot's Auto routing did not name a model.".to_owned(),
        ));
    };
    headers.push(("Copilot-Session-Token", session));
    let routed = Request { model, ..req.clone() };
    Ok((endpoint(Api::Codex, Thinking::Responses), headers, routed))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::credentials::Credential;
    use crate::listing;

    /// Needs a `copilot login` on this machine and the network: `cargo test copilot_live -- --ignored`.
    #[test]
    #[ignore]
    fn copilot_live() {
        let key = super::cli_token().unwrap();
        let ep = listing::endpoint("copilot", false, None).unwrap();
        let models = listing::fetch(&ep, Some(&Credential::Key(key.into()))).unwrap();
        println!("{:?}", models.iter().map(|m| &m.id).collect::<Vec<_>>());
        assert!(models.iter().any(|m| m.id == "gpt-4.1" && m.context == Some(64_000)));
        assert!(models.iter().any(|m| m.id == "auto"));
    }

    /// Asks "auto" for a tool call: the tools of the person's MCP servers ride on this.
    #[test]
    #[ignore]
    fn copilot_tool_live() {
        use crate::completion::{Event, Request, ToolSpec, Turn, run};
        use std::sync::atomic::AtomicBool;
        let key = Credential::Key(super::cli_token().unwrap().into());
        let ep = crate::completion::endpoint("copilot", false, None).unwrap();
        let req = Request {
            model: "auto".into(),
            system: None,
            context: None,
            turns: vec![Turn::user("What is the weather in Paris? Use the tool.")],
            think: None,
            tools: vec![ToolSpec {
                name: "weather".into(),
                description: "Weather for a city".into(),
                schema: serde_json::json!({"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}),
            }],
            cache_key: None,
        };
        let guarded = crate::guard::Guard::default().request(req, &mut Default::default());
        let mut calls = Vec::new();
        run(&ep, Some(&key), &guarded, &AtomicBool::new(false), &mut |ev| {
            if let Event::ToolCall(c) = ev {
                calls.push(c);
            }
        })
        .unwrap();
        println!("{calls:?}");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "weather");
    }

    /// Asks "auto" and a named chat model for one word each, through the real `completion::run`.
    #[test]
    #[ignore]
    fn copilot_chat_live() {
        use crate::completion::{Request, Turn, run};
        use std::sync::atomic::AtomicBool;
        let key = Credential::Key(super::cli_token().unwrap().into());
        let ep = crate::completion::endpoint("copilot", false, None).unwrap();
        for model in ["auto", "gpt-4.1"] {
            let req = Request {
                model: model.into(),
                system: None,
                context: None,
                turns: vec![Turn::user("Reply with the single word: ok")],
                think: None,
                tools: vec![],
                cache_key: None,
            };
            let guarded = crate::guard::Guard::default().request(req, &mut Default::default());
            let mut text = String::new();
            let r = run(&ep, Some(&key), &guarded, &AtomicBool::new(false), &mut |ev| {
                if let crate::completion::Event::Text(t) = ev {
                    text.push_str(&t);
                }
            });
            println!("{model}: {r:?} {text:?}");
            assert!(r.is_ok() && !text.is_empty());
        }
    }
}
