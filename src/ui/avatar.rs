//! An agent's face when it is a picture: decoded once and kept for as long as the app runs, so the
//! sidebar, the chat header and the form draw it without decoding again. See [`crate::avatars`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use rune::{Color, El, ImageCache, row};

use crate::avatars::{Avatar, preset};

thread_local! {
    static FACES: RefCell<Faces> = RefCell::new(Faces::default());
}

#[derive(Default)]
struct Faces {
    cache: Option<ImageCache>,
    /// By [`key`]; the cache frees pixels nothing holds, so the handles are kept here.
    loaded: HashMap<String, rune::Image>,
}

/// What tells one picture from another: a preset's id and the ink it is drawn in, or an
/// upload's fingerprint.
fn key(face: &Avatar, ink: [u8; 3]) -> String {
    match face {
        Avatar::Preset(id) => format!("preset:{id}:{ink:?}"),
        Avatar::Upload(u) => format!("upload:{}", u.key),
    }
}

/// A preset with its loose ink (the lines around the face, transparent between them, which
/// `assets/avatars` keeps as pure black) in `ink`, so it reads on a dark theme as on a light one.
/// The lines on the face itself stay dark.
fn inked(png: &[u8], ink: [u8; 3]) -> Option<(u32, u32, Vec<u8>)> {
    let mut rgba = image::load_from_memory(png).ok()?.to_rgba8();
    for px in rgba.pixels_mut() {
        if px.0[..3] == [0, 0, 0] {
            px.0[..3].copy_from_slice(&ink);
        }
    }
    let (w, h) = rgba.dimensions();
    Some((w, h, rgba.into_raw()))
}

impl Faces {
    fn image(&mut self, face: &Avatar, ink: [u8; 3]) -> Option<&rune::Image> {
        let key = key(face, ink);
        if !self.loaded.contains_key(&key) {
            let cache = self.cache.get_or_insert_with(|| {
                // A picture that finishes decoding asks the window for another frame.
                ImageCache::new(Arc::new(|| {
                    if let Some(app) = crate::app::handle() {
                        app.update(|_, _| {});
                    }
                }))
            });
            let image = match face {
                Avatar::Preset(id) => {
                    let (w, h, rgba) = inked(preset(id)?.png, ink)?;
                    let image = cache.rgba(w, h, rgba);
                    // A small picture, once per theme's ink: waiting keeps it from popping in
                    // when the theme changes, and a headless picture has it.
                    let _ = image.wait();
                    image
                }
                Avatar::Upload(u) => cache.load(Arc::<[u8]>::from(u.png.as_slice())),
            };
            self.loaded.insert(key.clone(), image);
        }
        self.loaded.get(&key)
    }
}

/// The picture as a rounded tile `size` points square, a preset's loose lines in `ink` (the
/// theme's text colour). Nothing is drawn for a preset this version does not have, which cannot
/// be saved (see [`Avatar::from_columns`]).
pub fn picture(face: &Avatar, size: f32, radius: f32, ink: Color) -> El {
    let tile = row().size(size, size).radius(radius);
    let ink = [ink.r, ink.g, ink.b].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
    FACES.with(|f| match f.borrow_mut().image(face, ink) {
        Some(image) => tile.pixels(image.pixels()),
        None => tile,
    })
}

/// Waits for these pictures to decode, so a headless picture of the screen has them.
#[cfg(debug_assertions)]
pub fn wait_all<'a>(faces: impl IntoIterator<Item = &'a Avatar>) {
    FACES.with(|f| {
        let mut f = f.borrow_mut();
        for face in faces {
            // Presets wait as they load; any ink does for an upload.
            if let Some(image) = f.image(face, [0; 3]) {
                let _ = image.wait();
            }
        }
    });
}
