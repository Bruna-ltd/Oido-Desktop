//! TypeSafe tools: an agent hands a piece of text, and optionally images, to a System One model and
//! gets back a typed judgment with probabilities (yes/no, one of some options, a score, where
//! something is) instead of more prose. They are only offered while TypeSafe is connected (see
//! [`crate::tools::offered`]).

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use crate::completion::ToolSpec;

pub const YES_NO: &str = "typesafe_yes_no";
pub const CHOOSE: &str = "typesafe_choose";
pub const SCORE: &str = "typesafe_score";
pub const LOCATE: &str = "typesafe_locate";
/// Pulls typed fields out of text and images, with a System One server's clairic.
pub const EXTRACT: &str = "extract_fields";

pub const BASE: &str = "https://api.typesafe.ai/v1";
pub const MODEL: &str = "jev-latest";
const TIMEOUT: Duration = Duration::from_secs(60);
/// The one question every call asks, by the name its answer comes back under.
const Q: &str = "q";
/// TypeSafe refuses an image over 16 MiB, and a request over 32 MiB; a few images stay far inside.
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_IMAGES: usize = 4;

/// The model a System One server answers questions with (Cloudflare's `clef`).
pub const CLEF: &str = "clef";
/// The model a System One server pulls out fields with (Cloudflare's `clairic`).
pub const CLAIRIC: &str = "clairic";
/// A System One model's job, as a server's `/models` list says it (`family`): answering
/// questions (clef's kind) or pulling out fields (clairic's).
pub const QUESTIONS: &str = "questions";
pub const FIELDS: &str = "fields";

/// A model's job from its id, for a server that does not say: `clef…` questions, `clairic…`
/// fields.
pub fn family_of(id: &str) -> Option<&'static str> {
    if id.starts_with(CLEF) {
        Some(QUESTIONS)
    } else if id.starts_with(CLAIRIC) {
        Some(FIELDS)
    } else {
        None
    }
}
/// clef refuses an image over 4 MiB.
const MAX_CLEF_IMAGE_BYTES: usize = 4 * 1024 * 1024;

pub fn is_tool(name: &str) -> bool {
    matches!(name, YES_NO | CHOOSE | SCORE | LOCATE | EXTRACT)
}

/// Whether a person's own System One server can answer `tool`: yes/no, choose and score. Finding
/// a box, and Jev, need TypeSafe itself.
pub fn server_answers(tool: &str) -> bool {
    matches!(tool, YES_NO | CHOOSE | SCORE)
}

/// How a backend is asked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// TypeSafe's `{base}/systemone`, images as assets.
    TypeSafe,
    /// A server taking Cloudflare's clef body at its URL as given, images as data URLs.
    Clef,
}

/// Where System One questions go: what kind of service, its address and its key (blank for a
/// server that needs none), and its name for errors.
#[derive(Clone)]
pub struct Backend {
    pub kind: Kind,
    pub url: String,
    pub key: zeroize::Zeroizing<String>,
    pub label: String,
    /// For a server, the model its list named for this job (`clef`, `clairic-flash`, …), sent in
    /// place of the default. Blank for TypeSafe.
    pub model: String,
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backend")
            .field("kind", &self.kind)
            .field("url", &self.url)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl Backend {
    /// TypeSafe at `base` ([`BASE`] outside tests).
    pub fn typesafe(base: &str, key: &str) -> Backend {
        Backend {
            kind: Kind::TypeSafe,
            url: base.to_owned(),
            key: zeroize::Zeroizing::new(key.to_owned()),
            label: "TypeSafe".to_owned(),
            model: String::new(),
        }
    }

    /// A person's own clef-compatible server at `url`, asking `model` (blank: the default).
    pub fn server(url: &str, key: &str, label: &str, model: &str) -> Backend {
        Backend {
            kind: Kind::Clef,
            url: url.to_owned(),
            key: zeroize::Zeroizing::new(key.to_owned()),
            label: label.to_owned(),
            model: model.to_owned(),
        }
    }
}

/// The backends that are connected, by what they answer: your own server's clef answers the
/// questions, TypeSafe the rest; only a clairic server pulls out fields.
#[derive(Clone, Default, Debug)]
pub struct Backends {
    pub typesafe: Option<Backend>,
    /// A server with clef.
    pub questions: Option<Backend>,
    /// A server with clairic.
    pub fields: Option<Backend>,
}

impl Backends {
    /// Who answers `tool`, if anyone can.
    pub fn for_tool(&self, tool: &str) -> Option<&Backend> {
        if tool == EXTRACT {
            self.fields.as_ref()
        } else if server_answers(tool) {
            self.questions.as_ref().or(self.typesafe.as_ref())
        } else {
            self.typesafe.as_ref()
        }
    }
}

/// What the connected backends can answer, without their keys: enough to decide what tools to
/// offer.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Answerers {
    pub typesafe: bool,
    /// A server with clef is connected.
    pub questions: bool,
    /// A server with clairic is connected.
    pub fields: bool,
}

impl Answerers {
    /// Whether `tool`, one that needs TypeSafe or a server (see
    /// [`crate::tools::needs_typesafe`]), can be answered now.
    pub fn can(self, tool: &str) -> bool {
        if tool == EXTRACT {
            self.fields
        } else if server_answers(tool) {
            self.typesafe || self.questions
        } else {
            self.typesafe
        }
    }

    /// Why `tool` can't be answered now, for the agent.
    pub fn why_not(tool: &str) -> &'static str {
        if tool == EXTRACT {
            "no System One server with clairic is connected"
        } else if server_answers(tool) {
            "neither TypeSafe nor a System One server is connected"
        } else {
            "TypeSafe is not connected"
        }
    }
}

pub fn specs() -> Vec<ToolSpec> {
    let content = json!({"type": "string", "description": "The text to judge, with whatever context the judgment needs. Optional when images are given."});
    let images = json!({
        "type": "array",
        "items": {"type": "string"},
        "description": "Optional images to judge, as PNG or JPEG files in the working folder (too big is shrunk to fit, too small is refused). They are called `image_1`, `image_2`, and so on: name them in the question."
    });
    let tool = |name: &str, description: &str, extra: Value, required: &[&str]| {
        let mut props = json!({"content": content, "images": images});
        props
            .as_object_mut()
            .into_iter()
            .for_each(|p| p.extend(extra.as_object().cloned().unwrap_or_default()));
        ToolSpec {
            name: name.into(),
            description: description.into(),
            schema: json!({"type": "object", "properties": props, "required": required}),
        }
    };
    vec![
        tool(
            YES_NO,
            "Ask TypeSafe whether something is true of a text or images, and get the probability of yes (0 to 1). Fast and calibrated: use it to classify or check, instead of reasoning it out. Near 0.5 means unsure.",
            json!({"question": {"type": "string", "description": "A yes/no question or a statement about the content."}}),
            &["question"],
        ),
        tool(
            CHOOSE,
            "Ask TypeSafe to pick the one option that best fits a text or images, and get the choice, its confidence and every option's probability. Use it to route or label.",
            json!({
                "question": {"type": "string", "description": "What to decide about the content."},
                "options": {
                    "type": "object",
                    "description": "The choices: each name with a short description of when it applies.",
                    "additionalProperties": {"type": "string"}
                }
            }),
            &["question", "options"],
        ),
        tool(
            SCORE,
            "Ask TypeSafe to rate a text or images on a scale you describe, and get the score (it can fall between levels), its confidence and each level's probability.",
            json!({
                "question": {"type": "string", "description": "What to rate."},
                "levels": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Up to 10 descriptions, lowest first. The first scores 0, the next 1, and so on."
                }
            }),
            &["question", "levels"],
        ),
        tool(
            LOCATE,
            "Ask TypeSafe where something is in an image, and get a box around it: top, bottom, left and right as fractions (0 to 1) of the image's height and width, from the top-left corner, with a confidence, and the same box in the image's own pixels. Screenshots work: take one into the working folder first (on Wayland, `grim shot.png` with the shell tool).",
            json!({"question": {"type": "string", "description": "What to find, and in which image, for example: the coffee mug in `image_1`. For a screenshot, a first step toward clicking on something."}}),
            &["question", "images"],
        ),
        ToolSpec {
            name: EXTRACT.into(),
            description: "Pull typed values out of a text or images (invoices, emails, forms, screenshots) with a System One model, instead of reading them yourself. Each field comes back as `value` (null when the input does not say) with a `confidence` (0 to 1); estimates also give `median`, `p10` and `p90`. Each `text` field costs a pass of its own, so prefer other types where they fit.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "content": {"type": "string", "description": "The text to read the fields from. Optional when images are given."},
                    "images": images,
                    "fields": {
                        "type": "object",
                        "description": "What to pull out, by name (letters, digits, `_`, `.`, `-`; starting with a letter or `_`). Each is an object with `type` and usually `instructions` (what it should hold). Types: `text`; `number` (optional `unit`, `decimals`, `integer`); `compute` (a value worked out from the input, e.g. a total); `date`, `time`, `datetime`, `duration` (`unit`: seconds to years); `boolean`; `enum` (with `enum`: the allowed values); `list` (`items`: \"text\", \"number\", \"date\", or {\"type\":\"object\",\"properties\":{…}}); `object` (`properties`: name to a text, number, boolean or enum spec); `estimate` (`min`, `max`, optional `step`). Example: {\"total\": {\"type\": \"number\", \"unit\": \"USD\", \"decimals\": 2}, \"due\": {\"type\": \"date\", \"instructions\": \"When payment is due\"}}.",
                        "additionalProperties": {"type": "object"}
                    }
                },
                "required": ["fields"]
            }),
        },
    ]
}

/// What a call is, for lists: the question it asks, or the fields it pulls out.
pub fn summary(args: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(args) else {
        return args.to_owned();
    };
    if let Some(fields) = v.get("fields").and_then(Value::as_object) {
        let names: Vec<&str> = fields.keys().map(String::as_str).collect();
        return format!("Fields: {}", names.join(", "));
    }
    v.get("question")
        .and_then(Value::as_str)
        .map_or_else(|| args.to_owned(), str::to_owned)
}

/// An image ready to send: its format and its bytes, base64, and the size the file really has
/// (what it was sent at may be smaller, see [`fit`]).
struct Picture {
    format: &'static str,
    data: String,
    size: (u32, u32),
}

impl Picture {
    fn new(format: &'static str, bytes: &[u8], size: (u32, u32)) -> Picture {
        Picture {
            format,
            data: STANDARD.encode(bytes),
            size,
        }
    }
}

/// TypeSafe takes images with both sides from 280 to 1568 pixels and refuses others rather than
/// resizing them; a screenshot is usually bigger.
const MIN_SIDE: u32 = 280;
const MAX_SIDE: u32 = 1568;

/// The bytes to send for an image: as they are when they fit, else shrunk to fit and saved as PNG.
/// One too small is refused, since stretching it would only blur it.
fn fit(given: &str, bytes: Vec<u8>) -> Result<Picture, String> {
    let unreadable = |e: image::ImageError| format!("{given} could not be read as an image: {e}.");
    let img = image::load_from_memory(&bytes).map_err(unreadable)?;
    let size = (img.width(), img.height());
    let (small, big) = (size.0.min(size.1), size.0.max(size.1));
    if big <= MAX_SIDE && small >= MIN_SIDE {
        let format = if bytes.starts_with(b"\x89PNG") {
            "png"
        } else {
            "jpg"
        };
        return Ok(Picture::new(format, &bytes, size));
    }
    let scale = f64::from(MAX_SIDE) / f64::from(big);
    if small < MIN_SIDE && (big <= MAX_SIDE || f64::from(small) * scale < f64::from(MIN_SIDE)) {
        return Err(format!(
            "{given} is {}x{} pixels, too narrow for TypeSafe, which needs both sides between {MIN_SIDE} and {MAX_SIDE}.",
            size.0, size.1
        ));
    }
    let shrunk = img.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Lanczos3);
    let mut out = std::io::Cursor::new(Vec::new());
    shrunk
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| format!("{given} could not be resized: {e}."))?;
    Ok(Picture::new("png", &out.into_inner(), size))
}

/// The image paths a call named, in order.
fn image_paths(v: &Value) -> Result<Vec<String>, String> {
    let Some(list) = v.get("images") else {
        return Ok(Vec::new());
    };
    let paths: Vec<String> = list
        .as_array()
        .ok_or("`images` must be a list of file paths.")?
        .iter()
        .map(|p| p.as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or("`images` must be a list of file paths.")?;
    if paths.len() > MAX_IMAGES {
        return Err(format!("At most {MAX_IMAGES} images can be sent at once."));
    }
    Ok(paths)
}

/// Reads the images from inside the agent's working folder, naming the first problem in words.
fn read_pictures(root: Option<&Path>, paths: &[String]) -> Result<Vec<Picture>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let root = root.ok_or("this agent has no working folder, so there are no image files to read. The person can choose one in the agent's settings.")?;
    paths
        .iter()
        .map(|given| {
            let path = crate::files::resolve(root, given)?;
            let size = std::fs::metadata(&path)
                .map_err(|e| format!("{given} could not be read: {e}."))?
                .len();
            if size > MAX_IMAGE_BYTES {
                return Err(format!("{given} is over 16 MiB, which is too large."));
            }
            let bytes =
                std::fs::read(&path).map_err(|e| format!("{given} could not be read: {e}."))?;
            if !bytes.starts_with(b"\x89PNG") && !bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
                return Err(format!("{given} is not a PNG or JPEG image."));
            }
            fit(given, bytes)
        })
        .collect()
}

/// The request `kind` takes for a call, or what is wrong with its arguments.
fn request(kind: Kind, name: &str, v: &Value, pictures: &[Picture]) -> Result<Value, String> {
    // clef takes 2 to 10 levels; TypeSafe also takes 1.
    let fewest = if kind == Kind::Clef { 2 } else { 1 };
    let text = |key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if name == EXTRACT {
        return fields_request(v, text("content"), pictures);
    }
    let question = text("question").ok_or("`question` is required and must be text.")?;
    let q = match name {
        YES_NO => json!({"type": "noul", "instructions": question}),
        CHOOSE => {
            let options = v
                .get("options")
                .and_then(Value::as_object)
                .filter(|o| !o.is_empty())
                .ok_or("`options` is required: an object of choice names and descriptions.")?;
            json!({"type": "choice", "instructions": question, "criteria": options})
        }
        SCORE => {
            let levels = v
                .get("levels")
                .and_then(Value::as_array)
                .filter(|l| (fewest..=10).contains(&l.len()))
                .ok_or(format!(
                    "`levels` is required: {fewest} to 10 descriptions, lowest first."
                ))?;
            json!({"type": "score", "instructions": question, "criteria": levels})
        }
        LOCATE => {
            if pictures.len() != 1 {
                return Err("`images` is required: exactly one image to look in.".into());
            }
            json!({"type": "box", "instructions": question})
        }
        other => return Err(format!("{other} is not a TypeSafe tool.")),
    };
    let content = text("content");
    if kind == Kind::Clef {
        return clef_request(q, content, pictures);
    }
    let mut request = json!({"model": MODEL, "questions": {Q: q}});
    if pictures.is_empty() {
        request["state"] = json!(content.ok_or("`content` is required and must be text.")?);
        return Ok(request);
    }
    let mut state = Map::new();
    let mut assets = Map::new();
    state.extend(content.map(|c| ("text".to_owned(), json!(c))));
    for (i, p) in pictures.iter().enumerate() {
        let reference = crate::model::new_id();
        state.insert(format!("image_{}", i + 1), json!(reference));
        assets.insert(
            reference,
            json!({"type": "image", "format": p.format, "data_base64": p.data}),
        );
    }
    request["state"] = Value::Object(state);
    request["assets"] = Value::Object(assets);
    Ok(request)
}

/// clef's body for question `q`: the text as `state`, images as data URLs in order.
fn clef_request(q: Value, content: Option<String>, pictures: &[Picture]) -> Result<Value, String> {
    if pictures.is_empty() && content.is_none() {
        return Err("`content` is required and must be text.".into());
    }
    let images = data_urls(pictures)?;
    let mut request = json!({
        "model": CLEF,
        "state": content.unwrap_or_default(),
        "questions": {Q: q},
    });
    if !images.is_empty() {
        request["images"] = json!(images);
    }
    Ok(request)
}

/// Images as clef and clairic take them: data URLs, each at most 4 MiB.
fn data_urls(pictures: &[Picture]) -> Result<Vec<String>, String> {
    pictures
        .iter()
        .enumerate()
        .map(|(i, p)| {
            // Base64 is 4 characters per 3 bytes.
            if p.data.len() / 4 * 3 > MAX_CLEF_IMAGE_BYTES {
                return Err(format!(
                    "image_{} is over 4 MiB, which is too large.",
                    i + 1
                ));
            }
            let mime = if p.format == "png" { "png" } else { "jpeg" };
            Ok(format!("data:image/{mime};base64,{}", p.data))
        })
        .collect()
}

/// clairic's body for an [`EXTRACT`] call: the fields as the agent wrote them (the server checks
/// them and says what is wrong), the text as `state`, images as data URLs.
fn fields_request(
    v: &Value,
    content: Option<String>,
    pictures: &[Picture],
) -> Result<Value, String> {
    let fields = v
        .get("fields")
        .and_then(Value::as_object)
        .filter(|f| !f.is_empty())
        .ok_or("`fields` is required: an object of field names and their specs.")?;
    if pictures.is_empty() && content.is_none() {
        return Err("`content` is required and must be text, unless images are given.".into());
    }
    let mut request = json!({
        "model": CLAIRIC,
        "state": content.unwrap_or_default(),
        "fields": fields,
    });
    let images = data_urls(pictures)?;
    if !images.is_empty() {
        request["images"] = json!(images);
    }
    Ok(request)
}

/// What clairic says about each field, for the agent: the value and how sure it is, plus a best
/// guess or an estimate's spread where given. Spans, decoders and token counts are left out.
fn fields_answer(body: &str) -> Result<String, String> {
    const KEPT: [&str; 7] = [
        "value",
        "confidence",
        "guess",
        "median",
        "p10",
        "p90",
        "failure_reason",
    ];
    let v: Value = serde_json::from_str(body).map_err(|_| "the reply was not JSON.")?;
    let answers = v
        .get("answers")
        .and_then(Value::as_object)
        .ok_or("the reply had no answers.")?;
    let mut out: Map<String, Value> = answers
        .iter()
        .map(|(name, a)| {
            let kept: Map<String, Value> = KEPT
                .iter()
                .filter_map(|k| a.get(*k).map(|x| ((*k).to_owned(), x.clone())))
                .collect();
            (name.clone(), Value::Object(kept))
        })
        .collect();
    if v.get("truncated").and_then(Value::as_bool) == Some(true) {
        out.insert(
            "_note".into(),
            json!("Some answers were cut short or invalid; check them."),
        );
    }
    Ok(Value::Object(out).to_string())
}

/// The answer to give the agent, from the service's reply. For a box, `looked_in` is the size of
/// the image searched, so the answer can also say where the box is in its pixels.
fn answer(body: &str, looked_in: Option<(u32, u32)>) -> Result<String, String> {
    let v: Value = serde_json::from_str(body).map_err(|_| "the reply was not JSON.")?;
    let mut a = v
        .pointer(&format!("/answers/{Q}"))
        .cloned()
        .ok_or("the reply had no answer.")?;
    let Some(o) = a.as_object_mut() else {
        return Err("the answer was not understood.".into());
    };
    o.remove("type");
    if let Some(p) = o.remove("noul") {
        o.insert("yes_probability".into(), p);
    }
    if let (Some((w, h)), Some(b)) = (looked_in, o.get("box").cloned()) {
        let edge = |k: &str, of: u32| (b[k].as_f64().unwrap_or(0.0) * f64::from(of)).round() as i64;
        let (left, right, top, bottom) = (
            edge("left", w),
            edge("right", w),
            edge("top", h),
            edge("bottom", h),
        );
        o.insert("image_size".into(), json!({"width": w, "height": h}));
        o.insert(
            "pixels".into(),
            json!({
                "left": left, "top": top, "right": right, "bottom": bottom,
                "center_x": (left + right) / 2, "center_y": (top + bottom) / 2
            }),
        );
    }
    Ok(a.to_string())
}

/// How likely it is that `question` is true of `content`, from 0 to 1. Blocks on the network, so
/// call it from a worker thread.
pub fn probability(
    to: &Backend,
    content: &str,
    question: &str,
    timeout: Duration,
) -> Result<f64, String> {
    let args = json!({"content": content, "question": question});
    let body = systemone(to, &request(to.kind, YES_NO, &args, &[])?, false, timeout)?;
    let answer: Value = serde_json::from_str(&answer(&body, None)?).map_err(|e| e.to_string())?;
    answer["yes_probability"]
        .as_f64()
        .ok_or_else(|| "the answer had no probability.".to_owned())
}

/// How likely each of several yes/no `questions` (by id) is true of `state` (text, or an object of
/// named fields the questions name in backticks), in one request, in the order asked. Blocks on the
/// network, so call it from a worker thread.
pub fn probabilities(
    to: &Backend,
    state: impl Into<Value>,
    questions: &[(&str, &str)],
    timeout: Duration,
) -> Result<Vec<f64>, String> {
    let asked: Map<String, Value> = questions
        .iter()
        .map(|(id, q)| ((*id).to_owned(), json!({"type": "noul", "instructions": q})))
        .collect();
    let model = if to.kind == Kind::Clef { CLEF } else { MODEL };
    let request = json!({"model": model, "state": state.into(), "questions": asked});
    let body = systemone(to, &request, false, timeout)?;
    let v: Value = serde_json::from_str(&body).map_err(|_| "the reply was not JSON.")?;
    questions
        .iter()
        .map(|(id, _)| {
            v.pointer(&format!("/answers/{id}/noul"))
                .and_then(Value::as_f64)
                .ok_or_else(|| format!("the reply had no answer to {id}."))
        })
        .collect()
}

/// Asks `to`, in words for the agent: the answer as JSON, or `Error: …`. Images are read from
/// inside `root`, the agent's working folder. Blocks on the network and the disk, so call it from
/// a worker thread.
pub fn run(to: &Backend, root: Option<&Path>, name: &str, args: &str) -> String {
    ask(to, root, name, args).unwrap_or_else(|why| format!("Error: {why}"))
}

fn ask(to: &Backend, root: Option<&Path>, name: &str, args: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(args).map_err(|_| "the arguments were not JSON.")?;
    let pictures = read_pictures(root, &image_paths(&v)?)?;
    let request = request(to.kind, name, &v, &pictures)?;
    let body = systemone(to, &request, !pictures.is_empty(), TIMEOUT)?;
    if name == EXTRACT {
        return fields_answer(&body);
    }
    answer(&body, (name == LOCATE).then(|| pictures[0].size))
}

/// One client for every request, so a Jev drive's steps reuse one connection instead of paying a
/// TCP and TLS handshake each. Timeouts are set per request.
static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
});
/// Answers that mean "busy, try again shortly": asked again up to [`RETRIES`] times, after
/// [`RETRY_PAUSE`], then twice that.
const BUSY: [u16; 3] = [429, 503, 529];
const RETRIES: u32 = 2;
const RETRY_PAUSE: Duration = Duration::from_millis(500);

/// Posts one request to `to` and gives back the reply's body, or what went wrong in words for the
/// agent. `images`: the request holds images, which TypeSafe takes only when told so. A reply
/// wrapped as Cloudflare's API wraps it (`{"result": …}`) is unwrapped. Blocks on the network, at
/// most `timeout`.
pub fn systemone(
    to: &Backend,
    request: &Value,
    images: bool,
    timeout: Duration,
) -> Result<String, String> {
    let who = &to.label;
    let url = match to.kind {
        Kind::TypeSafe => format!("{}/systemone", to.url),
        Kind::Clef => to.url.clone(),
    };
    let unreachable = || format!("{who} could not be reached.");
    let body = match (to.kind, request) {
        (Kind::Clef, Value::Object(o)) if !to.model.is_empty() => {
            let mut o = o.clone();
            o.insert("model".into(), json!(to.model));
            Value::Object(o).to_string()
        }
        _ => request.to_string(),
    };
    let mut attempt = 0;
    let (status, text) = loop {
        let mut call = AGENT
            .post(&url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Content-Type", "application/json");
        if !to.key.is_empty() {
            call = call.header("Authorization", &format!("Bearer {}", to.key.as_str()));
        }
        if images && to.kind == Kind::TypeSafe {
            // Images are off unless each request that has one says so.
            call = call.header("TypeSafe-Danger-Zone-Images", "true");
        }
        let mut resp = call.send(body.as_str()).map_err(|_| unreachable())?;
        let status = resp.status().as_u16();
        if BUSY.contains(&status) && attempt < RETRIES {
            std::thread::sleep(RETRY_PAUSE * 2u32.pow(attempt));
            attempt += 1;
            continue;
        }
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|_| unreachable())?;
        break (status, text);
    };
    match status {
        200..=299 => Ok(unwrapped(text)),
        401 | 403 => Err(format!(
            "{who} did not accept the key. The person can connect it again on the Providers page."
        )),
        400 | 413 | 422 => Err(format!("{who} refused the question: {}", detail(&text))),
        other => Err(format!("{who} answered HTTP {other}.")),
    }
}

/// The model's own reply out of Cloudflare's `{"result": …, "success": …}` wrapper; any other
/// body as it is.
fn unwrapped(text: String) -> String {
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(mut o)) if !o.contains_key("answers") && o.contains_key("result") => {
            o.remove("result").map_or(text, |r| r.to_string())
        }
        _ => text,
    }
}

/// The service's own words for what was wrong, cut short.
fn detail(body: &str) -> String {
    body.chars().take(300).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::testing::serve;

    fn req(name: &str, args: &str) -> Result<Value, String> {
        request(
            Kind::TypeSafe,
            name,
            &serde_json::from_str(args).unwrap_or(Value::Null),
            &[],
        )
    }

    /// A folder of real images, since they are decoded: a fine PNG and JPEG, a big one, and two
    /// that cannot fit, and a text file.
    fn folder() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(crate::model::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let blank = |name: &str, w, h| image::RgbImage::new(w, h).save(dir.join(name)).unwrap();
        blank("a.png", 400, 300);
        blank("b.jpg", 300, 300);
        blank("big.png", 3000, 1500);
        blank("tiny.png", 100, 100);
        blank("thin.png", 3000, 100);
        std::fs::write(dir.join("c.txt"), "hello").unwrap();
        dir
    }

    #[test]
    fn each_tool_builds_its_own_kind_of_question() {
        let q = |name, args: &str| req(name, args).unwrap()["questions"][Q].clone();
        let yes = q(YES_NO, r#"{"content":"c","question":"Is it spam?"}"#);
        assert_eq!(yes, json!({"type": "noul", "instructions": "Is it spam?"}));
        let pick = q(
            CHOOSE,
            r#"{"content":"c","question":"Tone?","options":{"angry":"upset","calm":"neutral"}}"#,
        );
        assert_eq!(pick["type"], "choice");
        assert_eq!(pick["criteria"]["calm"], "neutral");
        let rate = q(
            SCORE,
            r#"{"content":"c","question":"Urgency?","levels":["later","now"]}"#,
        );
        assert_eq!(rate["criteria"], json!(["later", "now"]));
        let whole = req(YES_NO, r#"{"content":" hi ","question":"q"}"#).unwrap();
        assert_eq!(
            (&whole["model"], &whole["state"]),
            (&json!(MODEL), &json!("hi"))
        );
    }

    #[test]
    fn bad_arguments_are_told_to_the_agent_not_sent() {
        for (name, args) in [
            (YES_NO, "nope"),
            (YES_NO, r#"{"content":"c"}"#),
            (CHOOSE, r#"{"content":"c","question":"q","options":{}}"#),
            (SCORE, r#"{"content":"c","question":"q","levels":[]}"#),
        ] {
            assert!(req(name, args).is_err(), "{name} {args}");
        }
        assert!(
            run(
                &Backend::typesafe("http://127.0.0.1:1", "k"),
                None,
                YES_NO,
                "{}"
            )
            .starts_with("Error: ")
        );
    }

    #[test]
    fn answers_come_back_without_the_wire_noise() {
        let yes =
            r#"{"model":"jev-latest","answers":{"q":{"type":"noul","noul":0.98}},"usage":{}}"#;
        assert_eq!(answer(yes, None).unwrap(), r#"{"yes_probability":0.98}"#);
        let pick = r#"{"answers":{"q":{"type":"choice","choice":"calm","confidence":0.9,"probabilities":{"calm":0.9}}}}"#;
        let v: Value = serde_json::from_str(&answer(pick, None).unwrap()).unwrap();
        assert_eq!((v["choice"].as_str(), v.get("type")), (Some("calm"), None));
        assert!(answer("{}", None).is_err());
    }

    #[test]
    fn a_call_is_posted_with_the_key_and_its_failures_are_explained() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"answers":{"q":{"type":"noul","noul":0.1}}}"#,
        )]);
        let args = r#"{"content":"hello","question":"Is it spam?"}"#;
        assert_eq!(
            run(
                &Backend::typesafe(&format!("{base}/v1"), "ts-key"),
                None,
                YES_NO,
                args
            ),
            r#"{"yes_probability":0.1}"#
        );
        let request = seen.recv().unwrap();
        assert!(request.starts_with("post /v1/systemone "), "{request}");
        assert!(
            request.contains("authorization: bearer ts-key"),
            "{request}"
        );
        assert!(request.contains(r#""type":"noul""#), "{request}");

        let (base, _) = serve(vec![(401, "{}")]);
        let told = run(
            &Backend::typesafe(&format!("{base}/v1"), "bad"),
            None,
            YES_NO,
            args,
        );
        assert!(told.contains("did not accept the key"), "{told}");
    }

    #[test]
    fn a_system_one_server_is_posted_clefs_body_at_its_url_and_its_wrapper_is_taken_off() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"result":{"model":"clef","answers":{"q":{"type":"noul","noul":0.7}}},"success":true}"#,
        )]);
        let to = Backend::server(&format!("{base}/e/x/v1/run"), "s-key", "Mine", "");
        let args = r#"{"content":"hello","question":"Is it spam?"}"#;
        assert_eq!(run(&to, None, YES_NO, args), r#"{"yes_probability":0.7}"#);
        let request = seen.recv().unwrap();
        assert!(request.starts_with("post /e/x/v1/run "), "{request}");
        assert!(request.contains("authorization: bearer s-key"), "{request}");
        assert!(request.contains(r#""model":"clef""#), "{request}");
        assert!(request.contains(r#""state":"hello""#), "{request}");
        assert!(!request.contains("danger-zone"), "{request}");

        let (base, seen) = serve(vec![(500, "{}")]);
        let told = run(&Backend::server(&base, "", "Mine", ""), None, YES_NO, args);
        assert_eq!(told, "Error: Mine answered HTTP 500.");
        assert!(
            !seen.recv().unwrap().contains("authorization"),
            "no key, no header"
        );
    }

    #[test]
    fn clef_takes_images_as_data_urls_and_needs_two_levels() {
        let dir = folder();
        let pics = read_pictures(Some(&dir), &["a.png".into()]).unwrap();
        let args = json!({"question": "Is it dark?"});
        let sent = request(Kind::Clef, YES_NO, &args, &pics).unwrap();
        assert_eq!(sent["state"], "");
        assert!(sent.get("assets").is_none());
        let url = sent["images"][0].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,iVBOR"), "{url}");
        let one = json!({"content": "c", "question": "Rate", "levels": ["bad"]});
        assert!(
            request(Kind::Clef, SCORE, &one, &[])
                .unwrap_err()
                .contains("2 to 10")
        );
        assert!(request(Kind::TypeSafe, SCORE, &one, &[]).is_ok());
        assert!(request(Kind::Clef, YES_NO, &json!({"question": "q"}), &[]).is_err());
    }

    #[test]
    fn your_own_server_answers_questions_and_typesafe_finds_boxes() {
        let both = Backends {
            typesafe: Some(Backend::typesafe(BASE, "t")),
            questions: Some(Backend::server("http://s/run", "", "Mine", "")),
            fields: None,
        };
        let kind = |b: &Backends, tool| b.for_tool(tool).map(|b| b.kind);
        assert_eq!(kind(&both, YES_NO), Some(Kind::Clef));
        assert_eq!(kind(&both, LOCATE), Some(Kind::TypeSafe));
        let server = Backends {
            typesafe: None,
            ..both.clone()
        };
        assert_eq!(kind(&server, SCORE), Some(Kind::Clef));
        assert_eq!(kind(&server, LOCATE), None);
        assert_eq!(kind(&server, EXTRACT), None, "fields need clairic");
        let typesafe = Backends {
            questions: None,
            ..both
        };
        assert_eq!(kind(&typesafe, CHOOSE), Some(Kind::TypeSafe));
    }

    #[test]
    fn fields_go_to_clairic_as_written_and_come_back_trimmed() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"model":"clairic-27b","answers":{"total":{"type":"number","value":1080,"confidence":0.99,"span":[4,8],"decoder":"x","tokens":3},"po":{"type":"text","value":null,"p_null":1}},"truncated":true,"usage":{"input_tokens":9,"output_tokens":0}}"#,
        )]);
        let to = Backend::server(&format!("{base}/v1/run"), "", "Mine", "clairic-flash");
        let args = r#"{"content":"Due $1080","fields":{"total":{"type":"number","unit":"USD"},"po":{"type":"text"}}}"#;
        let told: Value = serde_json::from_str(&run(&to, None, EXTRACT, args)).unwrap();
        assert_eq!(told["total"], json!({"value": 1080, "confidence": 0.99}));
        assert_eq!(told["po"], json!({"value": null}));
        assert!(told["_note"].is_string(), "truncated is said");
        let request = seen.recv().unwrap();
        assert!(
            request.contains(r#""model":"clairic-flash""#),
            "the listed model, {request}"
        );
        assert!(request.contains(r#""unit":"usd""#), "{request}");
        assert!(run(&to, None, EXTRACT, r#"{"content":"x"}"#).contains("`fields` is required"));
        assert_eq!(summary(args), "Fields: po, total");
    }

    #[test]
    fn several_questions_are_asked_in_one_request_and_answered_in_order() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"answers":{"b":{"type":"noul","noul":0.2},"a":{"type":"noul","noul":0.9}}}"#,
        )]);
        let got = probabilities(
            &Backend::typesafe(&format!("{base}/v1"), "k"),
            "the run",
            &[("a", "Did it work?"), ("b", "Is it reusable?")],
            TIMEOUT,
        );
        assert_eq!(got, Ok(vec![0.9, 0.2]));
        let request = seen.recv().unwrap();
        assert!(
            request.contains(r#""a":{"instructions":"did it work?","type":"noul"}"#),
            "{request}"
        );
        let (base, _) = serve(vec![(200, r#"{"answers":{"a":{"noul":0.9}}}"#)]);
        let half = probabilities(
            &Backend::typesafe(&format!("{base}/v1"), "k"),
            "x",
            &[("a", "?"), ("b", "?")],
            TIMEOUT,
        );
        assert_eq!(half, Err("the reply had no answer to b.".into()));
    }

    #[test]
    fn a_question_about_text_gives_back_its_probability() {
        let (base, seen) = serve(vec![(
            200,
            r#"{"answers":{"q":{"type":"noul","noul":0.85}}}"#,
        )]);
        let p = probability(
            &Backend::typesafe(&format!("{base}/v1"), "k"),
            "list my mail",
            "Is it?",
            TIMEOUT,
        );
        assert_eq!(p, Ok(0.85));
        assert!(seen.recv().unwrap().contains("list my mail"));
        let (base, _) = serve(vec![(500, "{}")]);
        assert!(
            probability(
                &Backend::typesafe(&format!("{base}/v1"), "k"),
                "x",
                "q",
                TIMEOUT
            )
            .is_err()
        );
    }

    #[test]
    fn a_busy_answer_is_asked_again_and_gives_up_after_two_retries() {
        let ok = r#"{"answers":{"q":{"type":"noul","noul":0.4}}}"#;
        let (base, seen) = serve(vec![(503, "{}"), (429, "{}"), (200, ok)]);
        let p = probability(
            &Backend::typesafe(&format!("{base}/v1"), "k"),
            "x",
            "q",
            TIMEOUT,
        );
        assert_eq!(p, Ok(0.4));
        assert_eq!(seen.try_iter().count(), 3);

        let (base, seen) = serve(vec![(529, "{}"), (529, "{}"), (529, "{}"), (200, ok)]);
        assert!(
            probability(
                &Backend::typesafe(&format!("{base}/v1"), "k"),
                "x",
                "q",
                TIMEOUT
            )
            .is_err()
        );
        assert_eq!(seen.try_iter().count(), 3, "two retries, then the error");
    }

    #[test]
    fn images_are_read_from_the_working_folder_and_sent_by_reference() {
        let dir = folder();
        let paths = |l: &[&str]| l.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        let pics = read_pictures(Some(&dir), &paths(&["a.png", "b.jpg"])).unwrap();
        assert_eq!((pics[0].format, pics[1].format), ("png", "jpg"));

        let args = json!({"question": "Is `image_1` a cat?", "images": ["a.png"]});
        let sent = request(Kind::TypeSafe, YES_NO, &args, &pics[..1]).unwrap();
        let reference = sent["state"]["image_1"].as_str().unwrap();
        assert_eq!(sent["assets"][reference]["type"], "image");
        assert_eq!(sent["assets"][reference]["data_base64"], pics[0].data);
        assert!(
            sent["state"].get("text").is_none(),
            "images alone need no text"
        );

        for (given, why) in [
            ("c.txt", "not a PNG or JPEG"),
            ("../escape.png", "outside the working folder"),
            ("missing.png", "could not be read"),
        ] {
            let e = read_pictures(Some(&dir), &paths(&[given])).err().unwrap();
            assert!(e.contains(why), "{given}: {e}");
        }
        assert!(
            read_pictures(None, &paths(&["a.png"]))
                .err()
                .unwrap()
                .contains("no working folder")
        );
        let big = read_pictures(Some(&dir), &paths(&["big.png"])).unwrap();
        assert_eq!(
            big[0].size,
            (3000, 1500),
            "its real size is kept for pixel positions"
        );
        let sent = image::load_from_memory(&STANDARD.decode(&big[0].data).unwrap()).unwrap();
        assert_eq!(
            (sent.width(), sent.height()),
            (1568, 784),
            "but it is sent shrunk to fit"
        );
        for given in ["tiny.png", "thin.png"] {
            let e = read_pictures(Some(&dir), &paths(&[given])).err().unwrap();
            assert!(e.contains("too narrow"), "{given}: {e}");
        }
        let many = paths(&["a.png"; 5]);
        assert!(image_paths(&json!({"images": many})).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn locating_needs_an_image_and_a_picture_call_sends_the_images_header() {
        assert!(
            req(LOCATE, r#"{"question":"the mug"}"#)
                .unwrap_err()
                .contains("images")
        );
        let dir = folder();
        let (base, seen) = serve(vec![(
            200,
            r#"{"answers":{"q":{"type":"box","box":{"top":0.2,"bottom":0.6,"left":0.1,"right":0.5},"confidence":0.9}}}"#,
        )]);
        let told = run(
            &Backend::typesafe(&format!("{base}/v1"), "ts-key"),
            Some(&dir),
            LOCATE,
            r#"{"question":"the mug in `image_1`","images":["a.png"]}"#,
        );
        let v: Value = serde_json::from_str(&told).unwrap();
        assert_eq!(
            (v["box"]["left"].as_f64(), v.get("type")),
            (Some(0.1), None)
        );
        let request = seen.recv().unwrap();
        assert!(
            request.contains("typesafe-danger-zone-images: true"),
            "{request}"
        );
        assert!(request.contains(r#""type":"box""#), "{request}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
