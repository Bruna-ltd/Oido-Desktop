//! An agent's generated face, for agents without a picture: a small soft-toy bot put together from
//! the parts in `assets/faces/` (cut from one sheet by `scripts/slice-faces.py`). Its body, eyes
//! and head piece come from its id, and its grey parts take its colour, so each agent looks
//! itself in every theme and stays so.
//!
//! It shows how the agent is doing: at rest it winks when its row is hovered; working, it glances
//! about (its antenna tip lights up and dims); waiting on you, it looks up curious inside a pulsing
//! amber ring.
//!
//! All motion is opacity on stacked layers (rune's loop engine), woken at a low frame rate and
//! held on a calm pose under reduced motion. Nothing moves at rest, so an idle sidebar costs no
//! frames.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use rune::{Color, Cycle, El, ImageCache, el};

use crate::model::AgentStatus;

/// The window wakes this often while only a face moves.
const FPS: f32 = 12.0;

macro_rules! parts {
    ($($name:literal),* $(,)?) => {
        /// Every part, by name, as its PNG.
        const PARTS: &[(&str, &[u8])] = &[
            $(($name, include_bytes!(concat!("../../assets/faces/", $name, ".png")))),*
        ];
    };
}

parts![
    "body-round",
    "body-pebble",
    "body-squircle",
    "body-dome",
    "body-screen",
    "body-blob",
    "eyes-dot",
    "eyes-tall",
    "eyes-wide",
    "eyes-wink",
    "eyes-curious",
    "eyes-side",
    "antenna",
    "antenna-bent",
    "sprout",
    "tip",
    "tip-lit",
    "ring",
];

/// A body, and where on it the eyes go (fractions of its width and height).
struct Body {
    part: &'static str,
    eyes: [f32; 2],
    /// Where a head piece stands, as a fraction of its width.
    crown: f32,
}

const BODIES: [Body; 6] = [
    Body {
        part: "body-round",
        eyes: [0.5, 0.48],
        crown: 0.5,
    },
    Body {
        part: "body-pebble",
        eyes: [0.5, 0.5],
        crown: 0.5,
    },
    Body {
        part: "body-squircle",
        eyes: [0.5, 0.48],
        crown: 0.5,
    },
    Body {
        part: "body-dome",
        eyes: [0.5, 0.56],
        crown: 0.5,
    },
    Body {
        part: "body-screen",
        eyes: [0.5, 0.5],
        crown: 0.5,
    },
    Body {
        part: "body-blob",
        eyes: [0.56, 0.56],
        crown: 0.62,
    },
];

/// What the id picks.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Look {
    body: usize,
    eyes: &'static str,
    head: Option<&'static str>,
}

impl Look {
    fn of(seed: &str) -> Look {
        // FNV-1a, then each choice from its own bits.
        let h = seed.bytes().fold(0x811c_9dc5u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
        let pick = |shift: u32, n: u32| ((h >> shift) % n) as usize;
        Look {
            body: pick(0, 6),
            eyes: ["eyes-dot", "eyes-tall", "eyes-wide"][pick(4, 3)],
            head: [
                None,
                Some("antenna"),
                Some("antenna"),
                Some("antenna-bent"),
                Some("sprout"),
            ][pick(12, 5)],
        }
    }
}

/// A decoded part and its size in pixels.
type Loaded = (rune::Image, [f32; 2]);

thread_local! {
    static PIXELS: RefCell<Parts> = RefCell::new(Parts::default());
}

#[derive(Default)]
struct Parts {
    cache: Option<ImageCache>,
    /// By part and tint; the cache frees pixels nothing holds, so the handles are kept here.
    loaded: HashMap<(&'static str, Option<[u8; 3]>), Loaded>,
}

/// The part's image, tinted with `tint` when given (its grey taking the colour, its light and
/// shade kept). `None` only for a name that isn't bundled.
fn part(name: &'static str, tint: Option<Color>) -> Option<Loaded> {
    // A quarter of the way to white: the toy's soft shading darkens it again.
    let key = tint.map(|c| {
        [c.r, c.g, c.b].map(|v| ((v.clamp(0.0, 1.0) * 0.75 + 0.25) * 255.0).round() as u8)
    });
    PIXELS.with(|p| {
        let mut p = p.borrow_mut();
        if let Some(hit) = p.loaded.get(&(name, key)) {
            return Some(hit.clone());
        }
        let png = PARTS.iter().find(|(n, _)| *n == name)?.1;
        let mut rgba = image::load_from_memory(png).ok()?.to_rgba8();
        let (w, h) = rgba.dimensions();
        if let Some(t) = key {
            for px in rgba.pixels_mut() {
                // The sheet's grey sits near 178; a little over shows the colour bright on its
                // lit side.
                let shade = f32::from(px[0]) / 160.0;
                for (c, t) in px.0[..3].iter_mut().zip(t) {
                    *c = (f32::from(t) * shade).min(255.0) as u8;
                }
            }
        }
        let cache = p.cache.get_or_insert_with(|| {
            ImageCache::new(Arc::new(|| {
                if let Some(app) = crate::app::handle() {
                    app.update(|_, _| {});
                }
            }))
        });
        let image = cache.rgba(w, h, rgba.into_raw());
        // ponytail: waits for the decode here (a small image, once per part and colour), so a
        // face never shows half-built and a headless picture has it.
        let _ = image.wait();
        let hit = (image, [w as f32, h as f32]);
        p.loaded.insert((name, key), hit.clone());
        Some(hit)
    })
}

/// The part's size in pixels, or nothing drawn for a missing one.
fn dims(name: &'static str) -> [f32; 2] {
    part(name, None).map_or([0.0; 2], |p| p.1)
}

/// The face `size` points square for the agent `seed`, in `color`, showing `status`.
pub fn face(seed: &str, color: Color, status: AgentStatus, size: f32) -> El {
    let look = Look::of(seed);
    let body = &BODIES[look.body];
    let [bw, bh] = dims(body.part);
    let mut e = el().size(size, size).a11y_hidden();
    if bw <= 0.0 {
        return e;
    }
    // Points per sheet pixel: the body takes most of the box, leaving the top for a head piece.
    let room = if look.head.is_some() { 0.82 } else { 0.96 };
    let s = size * room / bw.max(bh);
    let (bw, bh) = (bw * s, bh * s);
    let (bx, by) = ((size - bw) / 2.0, size - bh);
    let face = [bx + bw * body.eyes[0], by + bh * body.eyes[1]];

    // A part `scale` times its sheet size, centred on `at`.
    let place = |name: &'static str, tint: Option<Color>, scale: f32, at: [f32; 2]| {
        let Some((img, [w, h])) = part(name, tint) else {
            return el();
        };
        let (w, h) = (w * s * scale, h * s * scale);
        el().absolute(at[0] - w / 2.0, at[1] - h / 2.0)
            .size(w, h)
            .pixels(img.pixels())
            .a11y_hidden()
    };
    // The sheet draws the eyes large for its bodies; this sits them in proportion.
    const EYES: f32 = 0.62;
    let eyes = |name: &'static str, dx: f32, dy: f32| {
        place(name, None, EYES, [face[0] + dx * bw, face[1] + dy * bh])
    };

    if status == AgentStatus::Waiting {
        // Sized to the box whatever the sheet drew it at.
        let ring = place(
            "ring",
            None,
            size * 1.05 / (dims("ring")[0] * s).max(1.0),
            [size / 2.0, by + bh / 2.0],
        );
        e = e.child(ring.cycle(PULSE));
    }
    // The head piece, standing on the body's crown; the antenna's tip goes on top of it.
    let mut tip_at = None;
    if let Some(head) = look.head {
        let hh = dims(head)[1] * s * 0.42;
        let foot = [bx + bw * body.crown, by + 0.06 * bh];
        e = e.child(place(
            head,
            Some(color),
            0.42,
            [foot[0], foot[1] - hh / 2.0],
        ));
        if head == "antenna" {
            tip_at = Some([foot[0], foot[1] - hh]);
        }
    }
    e = e.child(place(
        body.part,
        Some(color),
        1.0,
        [bx + bw / 2.0, by + bh / 2.0],
    ));
    if let Some(at) = tip_at {
        e = e.child(place("tip", Some(color), 0.36, at));
        if status == AgentStatus::Running {
            e = e.child(place("tip-lit", None, 0.36, at).cycle(PULSE));
        }
    }
    match status {
        // A wink while the row is hovered.
        AgentStatus::Idle => e
            .child(eyes(look.eyes, 0.0, 0.0).group_opacity(1.0, 0.0))
            .child(eyes("eyes-wink", 0.0, 0.0).group_opacity(0.0, 1.0)),
        AgentStatus::Running => {
            // Glances left, right, then aside thinking, one at a time.
            let glances = [(look.eyes, -0.05), (look.eyes, 0.05), ("eyes-side", 0.0)];
            for (i, (name, dx)) in glances.into_iter().enumerate() {
                e = e.child(
                    eyes(name, dx, 0.0)
                        .key(format!("glance-{i}"))
                        .cycle(glance(i)),
                );
            }
            e
        }
        AgentStatus::Waiting => e.child(eyes("eyes-curious", 0.0, -0.03)),
    }
}

/// A soft pulse, full under reduced motion so the state still shows.
const PULSE: Cycle = Cycle {
    period: 1.4,
    phase: 0.0,
    stops: &[(0.0, 0.25), (0.5, 1.0), (1.0, 0.25)],
    still: 1.0,
    fps: FPS,
};

/// Shown for a third of the loop, the `i`th of three; the first holds under reduced motion.
fn glance(i: usize) -> Cycle {
    Cycle {
        period: 4.2,
        // Centred in its window, so no two glances meet at the clock's zero.
        phase: (i as f32 - 0.5) / 3.0,
        stops: &[(0.0, 1.0), (0.33, 1.0), (0.34, 0.0), (1.0, 0.0)],
        still: if i == 0 { 1.0 } else { 0.0 },
        fps: FPS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_keeps_its_look_and_agents_differ() {
        assert_eq!(Look::of("writer"), Look::of("writer"));
        let ids = [
            "writer",
            "fact-checker",
            "d3",
            "researcher",
            "scout",
            "editor",
            "bot-7",
            "ops",
        ];
        let bodies: std::collections::HashSet<_> = ids.iter().map(|id| Look::of(id).body).collect();
        assert!(
            bodies.len() >= 3,
            "too few bodies across {ids:?}: {bodies:?}"
        );
    }

    #[test]
    fn every_part_decodes() {
        for (name, png) in PARTS {
            assert!(
                image::load_from_memory(png).is_ok(),
                "{name} does not decode"
            );
        }
    }
}
