//! Asking a provider which models a key can use: where to ask, how, and how to read the answer.
//! This is also how a key is checked when it is connected: a key that cannot list models is not
//! a working key.

use std::time::Duration;

use serde_json::Value;

use crate::chatgpt;
use crate::credentials::{Credential, OAUTH_BETA};
use crate::models::{Caps, ModelInfo, RawModel, finish};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wire {
    /// `GET {base}/models` with a Bearer key: OpenAI and everything that copies it.
    OpenAi,
    /// Your own server, listed as [`Wire::OpenAi`] is. It is also asked what context it runs with,
    /// as llama-server says at `/props`.
    Server,
    Anthropic,
    Gemini,
    /// `GET {base}/models` with a Bearer key, answering `{"models":[{"name":..}]}`. Those are
    /// System One models, not chat models: asking only proves the key works.
    TypeSafe,
    /// A person's own System One server: it has no list, so it is posted one small clef question
    /// at its URL as given (see [`check_system_one`]).
    SystemOne,
    /// `GET {base}/models?client_version=..` with a ChatGPT plan's token, answering
    /// `{"models":[{"slug":..}]}`: the models the plan can run in Codex.
    Codex,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Endpoint {
    pub wire: Wire,
    /// Without a trailing slash.
    pub base: String,
}

const ANTHROPIC_VERSION: &str = "2023-06-01";
/// A list is read page by page, never more than this many, so a misbehaving server cannot loop us.
const MAX_PAGES: usize = 10;
const TIMEOUT: Duration = Duration::from_secs(20);

/// Where a provider's models are listed. `None` for a provider we do not know and a server with no URL.
pub fn endpoint(id: &str, custom: bool, base_url: Option<&str>) -> Option<Endpoint> {
    if custom {
        return base_url.map(|b| Endpoint {
            wire: if crate::providers::is_system_one(id) {
                Wire::SystemOne
            } else {
                Wire::Server
            },
            base: b.trim_end_matches('/').to_owned(),
        });
    }
    let (wire, base) = match id {
        "openai" => (Wire::OpenAi, "https://api.openai.com/v1"),
        "openrouter" => (Wire::OpenAi, "https://openrouter.ai/api/v1"),
        "nvidia" => (Wire::OpenAi, "https://integrate.api.nvidia.com/v1"),
        "deepseek" => (Wire::OpenAi, "https://api.deepseek.com/v1"),
        "qwen" => (
            Wire::OpenAi,
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        ),
        "kimi" => (Wire::OpenAi, "https://api.moonshot.ai/v1"),
        "mistral" => (Wire::OpenAi, "https://api.mistral.ai/v1"),
        "anthropic" => (Wire::Anthropic, "https://api.anthropic.com/v1"),
        "typesafe" => (Wire::TypeSafe, "https://api.typesafe.ai/v1"),
        "codex" => (Wire::Codex, chatgpt::BASE),
        "copilot" => (Wire::OpenAi, crate::copilot::BASE),
        "gemini" => (
            Wire::Gemini,
            "https://generativelanguage.googleapis.com/v1beta",
        ),
        _ => return None,
    };
    Some(Endpoint {
        wire,
        base: base.to_owned(),
    })
}

/// Why a list could not be had, in terms a person can act on.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The provider answered that the key is not accepted.
    Rejected,
    /// No answer: offline, a wrong address, a server that is down, or too slow.
    Unreachable,
    /// An answer we cannot use.
    Unexpected(String),
}

impl Error {
    /// A sentence for the form, naming the provider (`who`).
    pub fn describe(&self, who: &str) -> String {
        match self {
            Self::Rejected => format!("{who} did not accept the key. Check it and try again."),
            Self::Unreachable => format!(
                "Could not reach {who} to check the key. Check your connection and try again."
            ),
            Self::Unexpected(what) => {
                format!(
                    "{who} replied in a way that was not understood ({what}). If this is your own server, check the address ends in /v1."
                )
            }
        }
    }
}

/// The models `credential` can use at `ep`, ready for the picker: chat models only, named, and
/// sorted. Blocks on the network, so call it from a worker thread.
pub fn fetch(ep: &Endpoint, credential: Option<&Credential>) -> Result<Vec<ModelInfo>, Error> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    if ep.wire == Wire::SystemOne {
        return check_system_one(&agent, ep, credential);
    }
    let mut raws = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let req = page_request(ep, credential, cursor.as_deref());
        let body = get(&agent, ep.wire, &req)?;
        let (page, next) = parse_page(ep.wire, &body)?;
        raws.extend(page);
        match next {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    if ep.wire == Wire::Server {
        // What the server runs with beats what the list says the model was trained for.
        if let Some(n) = server_context(&agent, ep, credential) {
            for r in &mut raws {
                r.context = Some(n);
            }
        }
    }
    if ep.base == crate::copilot::BASE {
        // Not in the API's list: the way to the models the plan only reaches through Auto. Its
        // context is the least of what Auto may pick.
        raws.insert(
            0,
            RawModel {
                id: crate::copilot::AUTO.to_owned(),
                name: Some("Copilot Fusion (Auto)".to_owned()),
                caps: Caps {
                    vision: Some(true),
                    reasoning: Some(true),
                    tools: Some(true),
                },
                context: Some(200_000),
                ..RawModel::default()
            },
        );
    }
    Ok(finish_all(raws))
}

/// The context llama-server gives each request, from `/props` at the server's root (beside `/v1`).
/// `None` for a server that has no such page or does not say.
fn server_context(
    agent: &ureq::Agent,
    ep: &Endpoint,
    credential: Option<&Credential>,
) -> Option<u32> {
    let root = ep
        .base
        .rsplit_once('/')
        .filter(|(_, last)| {
            last.len() > 1
                && last.starts_with(['v', 'V'])
                && last[1..].bytes().all(|b| b.is_ascii_digit())
        })
        .map_or(ep.base.as_str(), |(root, _)| root);
    let req = Request {
        url: format!("{root}/props"),
        headers: credential
            .filter(|c| !c.token().is_empty())
            .map(|c| vec![("Authorization", format!("Bearer {}", c.token()))])
            .unwrap_or_default(),
    };
    let body = get(agent, Wire::Server, &req).ok()?;
    parse_props(&body)
}

fn parse_props(body: &str) -> Option<u32> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.pointer("/default_generation_settings/n_ctx")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
}

/// Applies the catalog and the chat filter, drops repeats, and orders by name.
pub fn finish_all(raws: Vec<RawModel>) -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = raws.into_iter().filter_map(finish).collect();
    models.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    models.dedup_by(|a, b| a.id == b.id);
    models
}

pub struct Request {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
}

/// One page's request. `cursor` is where the last page left off.
fn page_request(ep: &Endpoint, credential: Option<&Credential>, cursor: Option<&str>) -> Request {
    let mut headers = Vec::new();
    let url = match ep.wire {
        // A System One server is never listed (see `fetch`).
        Wire::OpenAi | Wire::Server | Wire::TypeSafe | Wire::SystemOne => {
            if let Some(c) = credential.filter(|c| !c.token().is_empty()) {
                headers.push(("Authorization", format!("Bearer {}", c.token())));
            }
            if ep.base == crate::copilot::BASE {
                // The list it gives depends on who asks, so ask as the CLI does.
                headers.extend(crate::copilot::CLIENT.iter().map(|&(k, v)| (k, v.to_owned())));
            }
            format!("{}/models", ep.base)
        }
        Wire::Anthropic => {
            match credential {
                Some(Credential::Subscription(token)) if !token.is_empty() => {
                    headers.push(("Authorization", format!("Bearer {}", token.as_str())));
                    headers.push(("anthropic-beta", OAUTH_BETA.to_owned()));
                }
                Some(Credential::Key(key)) if !key.is_empty() => {
                    headers.push(("x-api-key", key.to_string()));
                }
                _ => {}
            }
            headers.push(("anthropic-version", ANTHROPIC_VERSION.to_owned()));
            match cursor {
                Some(c) => format!("{}/models?limit=1000&after_id={}", ep.base, encode(c)),
                None => format!("{}/models?limit=1000", ep.base),
            }
        }
        Wire::Codex => {
            if let Some(Credential::Subscription(token)) =
                credential.filter(|c| !c.token().is_empty())
            {
                headers.extend(chatgpt::headers(token));
            }
            format!(
                "{}/models?client_version={}",
                ep.base,
                chatgpt::CLIENT_VERSION
            )
        }
        Wire::Gemini => {
            // The key goes in a header, not the URL, so it never lands in a log of addresses.
            if let Some(c) = credential.filter(|c| !c.token().is_empty()) {
                headers.push(("x-goog-api-key", c.token().to_owned()));
            }
            match cursor {
                Some(c) => format!("{}/models?pageSize=1000&pageToken={}", ep.base, encode(c)),
                None => format!("{}/models?pageSize=1000", ep.base),
            }
        }
    };
    Request { url, headers }
}

fn get(agent: &ureq::Agent, wire: Wire, req: &Request) -> Result<String, Error> {
    let mut call = agent.get(&req.url);
    for (name, value) in &req.headers {
        call = call.header(*name, value.as_str());
    }
    let mut resp = call.call().map_err(|_| Error::Unreachable)?;
    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|_| Error::Unreachable);
    match status {
        200..=299 => body,
        401 | 403 => Err(Error::Rejected),
        // Google answers a bad key with 400 and a reason in the body, not 401.
        400 if wire == Wire::Gemini
            && body.as_deref().is_ok_and(|b| b.contains("API_KEY_INVALID")) =>
        {
            Err(Error::Rejected)
        }
        other => Err(Error::Unexpected(format!("HTTP {other}"))),
    }
}

/// What a System One server is asked when connected, one per model it may run: tiny, so they
/// cost next to nothing.
const PROBES: [(&str, &str); 2] = [
    (
        crate::typesafe::CLEF,
        r#"{"model":"clef","state":"hello","questions":{"q":{"type":"noul","instructions":"Is this a greeting?"}}}"#,
    ),
    (
        crate::typesafe::CLAIRIC,
        r#"{"model":"clairic","state":"hello","fields":{"greeting":{"type":"boolean"}}}"#,
    ),
];

/// The System One models a server runs: from its `{url}/models` list when it has one (each
/// entry's `family` is `questions` or `fields`, else its id starts `clef` or `clairic`), otherwise
/// by asking it each of [`PROBES`]. A refused key or no answer at all is an error, and so is a
/// server that runs neither.
fn check_system_one(
    agent: &ureq::Agent,
    ep: &Endpoint,
    credential: Option<&Credential>,
) -> Result<Vec<ModelInfo>, Error> {
    let auth = credential
        .filter(|c| !c.token().is_empty())
        .map(|c| format!("Bearer {}", c.token()));
    let mut call = agent.get(&format!("{}/models", ep.base));
    if let Some(a) = &auth {
        call = call.header("Authorization", a.as_str());
    }
    let mut resp = call.call().map_err(|_| Error::Unreachable)?;
    match resp.status().as_u16() {
        401 | 403 => return Err(Error::Rejected),
        200..=299 => {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            let listed = system_one_models(&body);
            if !listed.is_empty() {
                return Ok(listed);
            }
        }
        _ => {}
    }
    probe_system_one(agent, ep, credential)
}

/// A System One model as saved: its id, and its job (`questions` or `fields`) as its name.
fn system_one_model(id: &str, family: &str) -> ModelInfo {
    ModelInfo {
        id: id.to_owned(),
        name: family.to_owned(),
        caps: Caps::default(),
        context: None,
    }
}

/// The clef and clairic models in a `{"data":[{"id","family"}]}` list.
fn system_one_models(body: &str) -> Vec<ModelInfo> {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    v.get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?;
            let family = match m.get("family").and_then(Value::as_str) {
                Some(f @ (crate::typesafe::QUESTIONS | crate::typesafe::FIELDS)) => f,
                _ => crate::typesafe::family_of(id)?,
            };
            Some(system_one_model(id, family))
        })
        .collect()
}

/// Asks a System One server each of [`PROBES`] and lists the models that answered, each answer
/// having `answers` (bare, or in Cloudflare's `result` wrapper).
fn probe_system_one(
    agent: &ureq::Agent,
    ep: &Endpoint,
    credential: Option<&Credential>,
) -> Result<Vec<ModelInfo>, Error> {
    let mut models = Vec::new();
    let mut last = String::new();
    for (model, probe) in PROBES {
        let mut call = agent
            .post(&ep.base)
            .header("Content-Type", "application/json");
        if let Some(c) = credential.filter(|c| !c.token().is_empty()) {
            call = call.header("Authorization", &format!("Bearer {}", c.token()));
        }
        let mut resp = call.send(probe).map_err(|_| Error::Unreachable)?;
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .read_to_string()
            .map_err(|_| Error::Unreachable)?;
        if matches!(status, 401 | 403) {
            return Err(Error::Rejected);
        }
        let answered = (200..300).contains(&status)
            && serde_json::from_str::<Value>(&body).is_ok_and(|v| {
                v.get("answers")
                    .or_else(|| v.pointer("/result/answers"))
                    .is_some()
            });
        if answered {
            models.extend(crate::typesafe::family_of(model).map(|f| system_one_model(model, f)));
        } else {
            last = format!("HTTP {status}");
        }
    }
    if models.is_empty() {
        return Err(Error::Unexpected(format!(
            "it answered neither a clef question nor a clairic field, {last}"
        )));
    }
    Ok(models)
}

/// One page of a list, and the cursor for the next, if there is one.
fn parse_page(wire: Wire, body: &str) -> Result<(Vec<RawModel>, Option<String>), Error> {
    let v: Value = serde_json::from_str(body).map_err(|_| Error::Unexpected("not JSON".into()))?;
    let list = |key: &str| {
        v.get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Unexpected(format!("no \"{key}\" list")))
    };
    match wire {
        Wire::OpenAi | Wire::Server => Ok((
            list("data")?.iter().filter_map(openai_model).collect(),
            None,
        )),
        Wire::TypeSafe | Wire::SystemOne => {
            // The list must be there for the key to count as checked, but it is not for agents.
            list("models")?;
            Ok((Vec::new(), None))
        }
        Wire::Codex => {
            let models = list("models")?
                .iter()
                // The list also holds models kept out of pickers: only the listed ones are offered.
                .filter(|m| {
                    m.get("visibility")
                        .and_then(Value::as_str)
                        .is_none_or(|v| v == "list")
                })
                .filter_map(codex_model)
                .collect();
            Ok((models, None))
        }
        Wire::Anthropic => {
            let models = list("data")?
                .iter()
                .filter_map(|m| {
                    Some(RawModel {
                        id: str_of(m, "id")?,
                        name: str_of(m, "display_name"),
                        ..RawModel::default()
                    })
                })
                .collect();
            let more = v.get("has_more").and_then(Value::as_bool).unwrap_or(false);
            let next = more.then(|| str_of(&v, "last_id")).flatten();
            Ok((models, next))
        }
        Wire::Gemini => {
            let models = list("models")?
                .iter()
                .filter_map(|m| {
                    let id = str_of(m, "name")?;
                    let chat = m
                        .get("supportedGenerationMethods")
                        .and_then(Value::as_array)
                        .map(|methods| {
                            methods
                                .iter()
                                .any(|x| x.as_str() == Some("generateContent"))
                        });
                    Some(RawModel {
                        id: id.strip_prefix("models/").unwrap_or(&id).to_owned(),
                        name: str_of(m, "displayName"),
                        chat,
                        context: count_of(m, &["inputTokenLimit"]),
                        ..RawModel::default()
                    })
                })
                .collect();
            let next = str_of(&v, "nextPageToken").filter(|t| !t.is_empty());
            Ok((models, next))
        }
    }
}

/// OpenAI's entry is just an id. OpenRouter's adds a name, its context and what each model takes
/// in and supports, which is declared, so it is believed. vLLM and Mistral name their context too.
fn openai_model(m: &Value) -> Option<RawModel> {
    // Copilot lists every model it knows: only those the plan enables, for chat, on the chat wire
    // are offered. Other providers carry none of these fields.
    let state = m.get("policy").and_then(|p| p.get("state")).and_then(Value::as_str);
    let wires = m.get("supported_endpoints").and_then(Value::as_array);
    let chat = m.pointer("/capabilities/type").and_then(Value::as_str);
    if state.is_some_and(|s| s != "enabled")
        || wires.is_some_and(|w| !w.iter().any(|x| x.as_str() == Some("/chat/completions")))
        || chat.is_some_and(|t| t != "chat")
    {
        return None;
    }
    let strings = |v: Option<&Value>| -> Option<Vec<String>> {
        v.and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
    };
    let inputs = strings(
        m.get("architecture")
            .and_then(|a| a.get("input_modalities")),
    );
    let params = strings(m.get("supported_parameters"));
    let caps = Caps {
        vision: inputs.map(|i| i.iter().any(|x| x == "image")),
        reasoning: params.as_ref().map(|p| {
            p.iter()
                .any(|x| x == "reasoning" || x == "include_reasoning")
        }),
        tools: params.map(|p| p.iter().any(|x| x == "tools")),
    };
    Some(RawModel {
        id: str_of(m, "id")?,
        name: str_of(m, "name"),
        caps,
        chat: None,
        context: count_of(
            m,
            &["context_length", "max_model_len", "max_context_length"],
        )
        // Copilot declares what a prompt may hold, which is less than its window.
        .or_else(|| {
            m.pointer("/capabilities/limits/max_prompt_tokens")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
        }),
    })
}

/// A Codex model: named by its `slug`, with what the list declares of its context, whether it
/// reasons and whether it takes pictures.
fn codex_model(m: &Value) -> Option<RawModel> {
    let caps = Caps {
        vision: m
            .get("input_modalities")
            .and_then(Value::as_array)
            .map(|inputs| inputs.iter().any(|x| x.as_str() == Some("image"))),
        reasoning: m
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|levels| !levels.is_empty()),
        tools: None,
    };
    Some(RawModel {
        id: str_of(m, "slug")?,
        name: str_of(m, "display_name"),
        caps,
        chat: None,
        context: count_of(m, &["context_window"]),
    })
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// The first of `keys` that holds a positive whole number that fits in a `u32`.
fn count_of(v: &Value, keys: &[&str]) -> Option<u32> {
    keys.iter()
        .filter_map(|k| v.get(*k).and_then(Value::as_u64))
        .find_map(|n| u32::try_from(n).ok().filter(|n| *n > 0))
}

/// Percent-encodes everything but the unreserved characters, for a cursor in a query string.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use crate::testing::serve;

    const OPENAI: &str = r#"{"object":"list","data":[
        {"id":"gpt-4o","object":"model","owned_by":"openai"},
        {"id":"text-embedding-3-large","object":"model"},
        {"id":"whisper-1","object":"model"},
        {"id":"gpt-4o-mini","object":"model"}]}"#;

    const OPENROUTER: &str = r#"{"data":[
        {"id":"anthropic/claude-opus-4-7","name":"Anthropic: Claude Opus 4.7",
         "architecture":{"input_modalities":["text","image"]},
         "supported_parameters":["tools","reasoning","temperature"]},
        {"id":"meta/llama-3","name":"Llama 3","architecture":{"input_modalities":["text"]},
         "supported_parameters":["temperature"]}]}"#;

    fn at(wire: Wire, base: &str) -> Endpoint {
        Endpoint {
            wire,
            base: base.to_owned(),
        }
    }

    #[test]
    fn typesafe_is_checked_with_its_key_and_lists_no_chat_models() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"models":[{"name":"jev-latest","description":"d","release_date":"2026-09-15"}]}"#,
        )]);
        let ep = at(Wire::TypeSafe, &format!("{base}/v1"));
        assert_eq!(fetch(&ep, Some(&Credential::key("ts-key"))), Ok(Vec::new()));
        let request = seen.recv().unwrap();
        assert!(request.starts_with("get /v1/models "), "{request}");
        assert!(
            request.contains("authorization: bearer ts-key"),
            "{request}"
        );

        let (base, _) = serve(vec![(401, "{}")]);
        assert_eq!(
            fetch(
                &at(Wire::TypeSafe, &format!("{base}/v1")),
                Some(&Credential::key("bad"))
            ),
            Err(Error::Rejected)
        );
        assert_eq!(
            endpoint("typesafe", false, None).unwrap().wire,
            Wire::TypeSafe
        );
    }

    #[test]
    fn a_system_one_server_is_read_from_its_list_or_else_asked() {
        let ids = |got: Result<Vec<ModelInfo>, Error>| -> Vec<(String, String)> {
            got.unwrap().into_iter().map(|m| (m.id, m.name)).collect()
        };
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        let list = r#"{"data":[{"id":"clairic-flash","family":"fields"},{"id":"clef","family":"questions"},{"id":"decider","family":"questions"},{"id":"llama"}],"object":"list"}"#;
        let (base, seen) = serve(vec![(200, list)]);
        let ep = endpoint("systemone:mine", true, Some(&format!("{base}/v1/run"))).unwrap();
        assert_eq!(ep.wire, Wire::SystemOne);
        assert_eq!(
            ids(fetch(&ep, Some(&Credential::key("k")))),
            [
                pair("clairic-flash", "fields"),
                pair("clef", "questions"),
                pair("decider", "questions")
            ]
        );
        let request = seen.recv().unwrap();
        assert!(request.starts_with("get /v1/run/models "), "{request}");
        assert!(request.contains("authorization: bearer k"), "{request}");

        let ok = r#"{"answers":{"q":{"type":"noul","noul":0.9}}}"#;
        let (base, seen) = serve(vec![(404, "{}"), (200, ok), (422, "{}")]);
        let ep = at(Wire::SystemOne, &format!("{base}/v1/run"));
        assert_eq!(ids(fetch(&ep, None)), [pair("clef", "questions")]);
        let _ = seen.recv().unwrap();
        let probe = seen.recv().unwrap();
        assert!(probe.starts_with("post /v1/run "), "{probe}");
        assert!(probe.contains(r#""model":"clef""#), "{probe}");
        assert!(seen.recv().unwrap().contains(r#""model":"clairic""#));

        let (base, _) = serve(vec![
            (200, r#"{"data":[]}"#),
            (400, r#"{"error":"unknown model"}"#),
            (200, r#"{"result":{"answers":{}},"success":true}"#),
        ]);
        let ep = at(Wire::SystemOne, &base);
        assert_eq!(
            ids(fetch(&ep, None)),
            [pair("clairic", "fields")],
            "Cloudflare's wrapper"
        );
        let (base, _) = serve(vec![(401, "{}")]);
        assert_eq!(
            fetch(&at(Wire::SystemOne, &base), None),
            Err(Error::Rejected)
        );
        let (base, _) = serve(vec![(404, "{}"), (200, r#"{"data":[]}"#), (500, "{}")]);
        assert!(matches!(
            fetch(&at(Wire::SystemOne, &base), None),
            Err(Error::Unexpected(_))
        ));
    }

    #[test]
    fn built_in_providers_have_an_address_and_a_server_uses_its_own() {
        assert_eq!(
            endpoint("openai", false, None).unwrap().base,
            "https://api.openai.com/v1"
        );
        assert_eq!(
            endpoint("anthropic", false, None).unwrap().wire,
            Wire::Anthropic
        );
        assert_eq!(endpoint("gemini", false, None).unwrap().wire, Wire::Gemini);
        assert_eq!(
            endpoint("llama-server:mine", true, Some("http://box.local:9000/v1/"))
                .unwrap()
                .base,
            "http://box.local:9000/v1"
        );
        assert!(
            endpoint("llama-server:x", true, None).is_none(),
            "a server with no address cannot be asked"
        );
        assert!(endpoint("nobody", false, None).is_none());
    }

    #[test]
    fn requests_carry_the_key_the_way_each_provider_wants_it() {
        let r = page_request(
            &at(Wire::OpenAi, "http://x/v1"),
            Some(&Credential::key("sk-1")),
            None,
        );
        assert_eq!(r.url, "http://x/v1/models");
        assert_eq!(r.headers, vec![("Authorization", "Bearer sk-1".to_owned())]);
        assert!(
            page_request(&at(Wire::OpenAi, "http://x/v1"), None, None)
                .headers
                .is_empty(),
            "a server with no key sends none"
        );

        let r = page_request(
            &at(Wire::Anthropic, "http://x/v1"),
            Some(&Credential::key("sk-a")),
            Some("model_9"),
        );
        assert_eq!(r.url, "http://x/v1/models?limit=1000&after_id=model_9");
        assert!(
            r.headers.contains(&("x-api-key", "sk-a".to_owned()))
                && r.headers.iter().any(|(n, _)| *n == "anthropic-version")
        );

        let r = page_request(
            &at(Wire::Anthropic, "http://x/v1"),
            Some(&Credential::subscription("sk-ant-oat-1")),
            None,
        );
        assert!(
            r.headers
                .contains(&("Authorization", "Bearer sk-ant-oat-1".to_owned())),
            "a subscription is a bearer token: {:?}",
            r.headers
        );
        assert!(
            r.headers.iter().any(|(n, v)| *n == "anthropic-beta"
                && v.contains("oauth-2025-04-20")
                && v.contains("claude-code-20250219")),
            "and needs the subscription betas"
        );
        assert!(!r.headers.iter().any(|(n, _)| *n == "x-api-key"));

        let r = page_request(
            &at(Wire::Gemini, "http://x/v1beta"),
            Some(&Credential::key("g-1")),
            Some("a+b/c="),
        );
        assert_eq!(
            r.url,
            "http://x/v1beta/models?pageSize=1000&pageToken=a%2Bb%2Fc%3D"
        );
        assert!(!r.url.contains("g-1"), "the key is never in the address");
        assert_eq!(r.headers, vec![("x-goog-api-key", "g-1".to_owned())]);
    }

    #[test]
    fn an_openai_style_list_is_filtered_named_and_sorted() {
        let (page, next) = parse_page(Wire::OpenAi, OPENAI).unwrap();
        assert!(next.is_none());
        let models = finish_all(page);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["gpt-4o", "gpt-4o-mini"],
            "embeddings and speech are gone"
        );
        assert_eq!(models[0].name, "GPT-4o", "the catalog supplies the name");
    }

    #[test]
    fn what_openrouter_declares_is_believed() {
        let models = finish_all(parse_page(Wire::OpenAi, OPENROUTER).unwrap().0);
        let opus = models
            .iter()
            .find(|m| m.id == "anthropic/claude-opus-4-7")
            .unwrap();
        assert_eq!(opus.name, "Anthropic: Claude Opus 4.7");
        assert_eq!(
            opus.caps,
            Caps {
                vision: Some(true),
                reasoning: Some(true),
                tools: Some(true)
            }
        );
        let llama = models.iter().find(|m| m.id == "meta/llama-3").unwrap();
        assert_eq!(
            llama.caps,
            Caps {
                vision: Some(false),
                reasoning: Some(false),
                tools: Some(false)
            }
        );
    }

    #[test]
    fn anthropic_pages_and_gemini_marks_which_models_chat() {
        let (page, next) =
            parse_page(Wire::Anthropic, r#"{"data":[{"id":"claude-x","display_name":"Claude X","type":"model"}],"has_more":true,"last_id":"claude-x"}"#).unwrap();
        assert_eq!(
            (page[0].name.as_deref(), next.as_deref()),
            (Some("Claude X"), Some("claude-x"))
        );
        let (_, last) = parse_page(
            Wire::Anthropic,
            r#"{"data":[],"has_more":false,"last_id":"z"}"#,
        )
        .unwrap();
        assert!(last.is_none(), "has_more false ends the list");

        let body = r#"{"models":[
            {"name":"models/gemini-2.5-pro","displayName":"Gemini 2.5 Pro","supportedGenerationMethods":["generateContent","countTokens"]},
            {"name":"models/text-embedding-004","displayName":"Embedding","supportedGenerationMethods":["embedContent"]}],
            "nextPageToken":"tok"}"#;
        let (page, next) = parse_page(Wire::Gemini, body).unwrap();
        assert_eq!(next.as_deref(), Some("tok"));
        let models = finish_all(page);
        assert_eq!(models.len(), 1);
        assert_eq!(
            (models[0].id.as_str(), models[0].name.as_str()),
            ("gemini-2.5-pro", "Gemini 2.5 Pro")
        );
    }

    #[test]
    fn a_reply_that_is_not_a_model_list_is_unexpected_not_a_panic() {
        assert!(matches!(
            parse_page(Wire::OpenAi, "<html>hi</html>"),
            Err(Error::Unexpected(_))
        ));
        assert!(matches!(
            parse_page(Wire::OpenAi, r#"{"error":"no"}"#),
            Err(Error::Unexpected(_))
        ));
        assert!(matches!(
            parse_page(Wire::Gemini, r#"{"data":[]}"#),
            Err(Error::Unexpected(_))
        ));
    }

    #[test]
    fn fetching_sends_the_key_and_returns_the_models() {
        let (base, seen) = serve(vec![(200, OPENAI)]);
        let models = fetch(
            &at(Wire::OpenAi, &format!("{base}/v1")),
            Some(&Credential::key("sk-test-123")),
        )
        .unwrap();
        assert_eq!(models.len(), 2);
        let request = seen.recv().unwrap();
        assert!(request.starts_with("get /v1/models "), "{request}");
        assert!(request.contains("authorization: bearer sk-test-123"));
    }

    #[test]
    fn a_server_is_asked_the_context_it_runs_with_which_beats_the_list() {
        let (base, seen) = serve(vec![
            (
                200,
                r#"{"data":[{"id":"qwen","max_model_len":131072},{"id":"llama"}]}"#,
            ),
            (200, r#"{"default_generation_settings":{"n_ctx":8192}}"#),
        ]);
        let models = fetch(
            &at(Wire::Server, &format!("{base}/v1")),
            Some(&Credential::key("sk-s")),
        )
        .unwrap();
        assert!(models.iter().all(|m| m.context == Some(8192)), "{models:?}");
        let _ = seen.recv().unwrap();
        let props = seen.recv().unwrap();
        assert!(props.starts_with("get /props "), "at the root: {props}");
        assert!(props.contains("authorization: bearer sk-s"));

        let (base, _) = serve(vec![(
            200,
            r#"{"data":[{"id":"qwen","max_model_len":131072}]}"#,
        )]);
        let models = fetch(&at(Wire::Server, &format!("{base}/v1")), None).unwrap();
        assert_eq!(
            models[0].context,
            Some(131_072),
            "no /props: the list's word stands"
        );
    }

    #[test]
    fn each_list_shape_declares_its_context_under_its_own_name() {
        let openai = r#"{"data":[
            {"id":"a","context_length":200000},
            {"id":"b","max_context_length":32000},
            {"id":"c","context_length":0},
            {"id":"d"}]}"#;
        let got: Vec<_> = parse_page(Wire::OpenAi, openai)
            .unwrap()
            .0
            .into_iter()
            .map(|r| r.context)
            .collect();
        assert_eq!(got, vec![Some(200_000), Some(32_000), None, None]);
        let gemini = r#"{"models":[{"name":"models/gemini-x","inputTokenLimit":1048576}]}"#;
        assert_eq!(
            parse_page(Wire::Gemini, gemini).unwrap().0[0].context,
            Some(1_048_576)
        );
        assert_eq!(parse_props(r#"{"default_generation_settings":{}}"#), None);
    }

    #[test]
    fn fetching_follows_anthropics_pages_with_the_cursor() {
        let (base, seen) = serve(vec![
            (
                200,
                r#"{"data":[{"id":"claude-a","display_name":"A"}],"has_more":true,"last_id":"claude-a"}"#,
            ),
            (
                200,
                r#"{"data":[{"id":"claude-b","display_name":"B"}],"has_more":false,"last_id":"claude-b"}"#,
            ),
        ]);
        let models = fetch(&at(Wire::Anthropic, &base), Some(&Credential::key("sk-a"))).unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["claude-a", "claude-b"]
        );
        let first = seen.recv().unwrap();
        let second = seen.recv().unwrap();
        assert!(
            first.contains("x-api-key: sk-a") && first.contains("anthropic-version: 2023-06-01")
        );
        assert!(second.contains("after_id=claude-a"));
    }

    #[test]
    fn a_rejected_key_an_unreachable_server_and_a_broken_one_are_told_apart() {
        let (base, _) = serve(vec![(401, r#"{"error":"bad key"}"#)]);
        assert_eq!(
            fetch(&at(Wire::OpenAi, &base), Some(&Credential::key("bad"))),
            Err(Error::Rejected)
        );

        let (base, _) = serve(vec![(
            400,
            r#"{"error":{"status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}"#,
        )]);
        assert_eq!(
            fetch(&at(Wire::Gemini, &base), Some(&Credential::key("bad"))),
            Err(Error::Rejected),
            "google says 400, not 401"
        );

        let (base, _) = serve(vec![(500, "oops")]);
        assert_eq!(
            fetch(&at(Wire::OpenAi, &base), None),
            Err(Error::Unexpected("HTTP 500".into()))
        );

        let closed = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        assert_eq!(
            fetch(&at(Wire::OpenAi, &closed), None),
            Err(Error::Unreachable)
        );
    }

    #[test]
    fn the_messages_name_the_provider_and_say_what_to_do() {
        assert!(
            Error::Rejected
                .describe("OpenAI")
                .contains("OpenAI did not accept the key")
        );
        assert!(
            Error::Unreachable
                .describe("Anthropic")
                .contains("Could not reach Anthropic")
        );
        let m = Error::Unexpected("HTTP 404".into()).describe("My server");
        assert!(m.contains("HTTP 404") && m.contains("/v1"));
    }

    #[test]
    fn codex_lists_the_models_a_plan_can_run_asking_as_that_account() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"models":[
                {"slug":"gpt-5.3-codex","display_name":"GPT-5.3 Codex","visibility":"list",
                 "context_window":272000,"input_modalities":["text","image"],
                 "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
                {"slug":"kept-out","display_name":"Kept out","visibility":"hide"},
                {"slug":"gpt-5.1-codex-mini","visibility":"list"}]}"#,
        )]);
        let token = crate::testing::access_token(Some("acct-1"));
        let models = fetch(
            &at(Wire::Codex, &base),
            Some(&Credential::subscription(&token)),
        )
        .unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gpt-5.1-codex-mini", "gpt-5.3-codex"]);
        let top = &models[1];
        assert_eq!(top.name, "GPT-5.3 Codex");
        assert_eq!(top.context, Some(272_000));
        assert_eq!(
            (top.caps.vision, top.caps.reasoning),
            (Some(true), Some(true))
        );
        assert_eq!(models[0].caps, Caps::default(), "unsaid stays unknown");

        let request = seen.recv().unwrap();
        assert!(
            request.starts_with(&format!(
                "get /models?client_version={} ",
                chatgpt::CLIENT_VERSION
            )),
            "{request}"
        );
        assert!(request.contains("chatgpt-account-id: acct-1"), "{request}");
        assert!(
            request.contains(&format!("authorization: bearer {}", token.to_lowercase())),
            "{request}"
        );

        let ep = endpoint("codex", false, None).unwrap();
        assert_eq!((ep.wire, ep.base.as_str()), (Wire::Codex, chatgpt::BASE));
    }
}
