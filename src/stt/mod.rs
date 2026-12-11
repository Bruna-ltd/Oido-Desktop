//! Speech to text on this computer (docs/voice-notes.md): Parakeet TDT 0.6B v3 through
//! sherpa-onnx, the model fetched once when Settings → Voice notes is turned on.
//!
//! One worker thread owns the recognizer. It loads on the first job, and lets go of it (about
//! 1.3 GB) after [`IDLE`] with none. Jobs run one at a time.

mod audio;
mod mic;
pub mod model;

pub use audio::sniff;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, VadModelConfig, VoiceActivityDetector,
};

use crate::app::App;
use crate::store::Store;

/// Whether Settings → Voice notes is on. Off unless turned on: it means a big download.
pub const ON: &str = "voice.on";
/// How long the loaded model is kept with nothing to do.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// Threads for one job: more than 4 was slower, not faster (docs/voice-notes.md, ADR-4).
const MAX_THREADS: usize = 4;
/// How many loudness readings the composer shows while dictating.
pub const BARS: usize = 16;
/// The VAD's window, in samples.
const WINDOW: usize = 512;

/// Where the speech model stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Model {
    Missing,
    /// Being fetched: this many bytes of [`model::total`] so far.
    Downloading(u64),
    Ready,
    Failed(String),
}

/// Settings → Voice notes: on or off, and the model; and dictating into the composer.
#[derive(Debug)]
pub struct Voice {
    pub on: bool,
    pub model: Model,
    /// Set to stop a download under way.
    cancel: Arc<AtomicBool>,
    /// The microphone, while dictating.
    recording: Option<mic::Recording>,
    /// How loud the last [`BARS`] readings were (0 to 1), newest last, while dictating.
    pub levels: std::collections::VecDeque<f32>,
    /// When dictating started.
    pub since: Option<std::time::Instant>,
    /// What was dictated is being turned into words.
    pub writing: bool,
}

impl Voice {
    pub fn load(store: Option<&Store>) -> Voice {
        let on = store
            .and_then(|db| db.setting::<bool>(ON).ok().flatten())
            .unwrap_or(false);
        let model = if model::dir().is_some_and(|d| model::installed(&d)) {
            Model::Ready
        } else {
            Model::Missing
        };
        Voice {
            on,
            model,
            cancel: Arc::new(AtomicBool::new(false)),
            recording: None,
            levels: std::collections::VecDeque::new(),
            since: None,
            writing: false,
        }
    }

    /// Whether the microphone is on, for dictating.
    pub fn recording(&self) -> bool {
        self.since.is_some()
    }

    /// Stops the microphone, if it is on, throwing away what it heard.
    fn hang_up(&mut self) -> Option<mic::Recording> {
        self.since = None;
        self.recording.take()
    }

    /// Whether a voice note can be turned into words now.
    pub fn ready(&self) -> bool {
        self.on && self.model == Model::Ready
    }
}

impl App {
    /// Settings: voice notes turned into words, or not. Turning them on fetches the model if it
    /// is not here yet; turning them off stops a download under way and keeps what is here.
    pub fn set_voice_on(&mut self, on: bool) {
        self.voice.on = on;
        self.save("the voice notes setting", |db| db.set_setting(ON, &on));
        if on {
            if matches!(self.voice.model, Model::Missing | Model::Failed(_)) {
                self.download_voice_model();
            }
        } else {
            self.cancel_voice_download();
            self.voice.hang_up();
            unload();
        }
    }

    /// The composer's microphone: starts dictating, or stops and writes what was said into the
    /// message where the caret is.
    pub fn toggle_dictation(&mut self) {
        if let Some(rec) = self.voice.hang_up() {
            self.voice.writing = true;
            self.spawn(
                move || transcribe_samples(rec.stop()),
                |s, words| {
                    s.voice.writing = false;
                    match words {
                        Ok(words) => {
                            let edit = &mut s.composer.edit;
                            let (at, _) = edit.range();
                            let spaced = edit.text[..at]
                                .chars()
                                .next_back()
                                .is_some_and(|c| !c.is_whitespace());
                            edit.insert(&if spaced { format!(" {words}") } else { words });
                            edit.focused = true;
                            s.composer.notice = None;
                        }
                        Err(why) => {
                            s.composer.notice = Some(format!("Nothing was written: {why}."))
                        }
                    }
                },
            );
            return;
        }
        if self.voice.writing {
            return;
        }
        if !self.voice.ready() {
            self.composer.notice = Some(
                "To dictate, turn on Voice notes in Settings (the speech model is fetched once)."
                    .to_owned(),
            );
            return;
        }
        let level = |l: f32| {
            crate::app::on_ui_thread(move |s| {
                if s.voice.recording.is_some() {
                    let levels = &mut s.voice.levels;
                    if levels.len() == BARS {
                        levels.pop_front();
                    }
                    levels.push_back(l);
                }
            });
        };
        match mic::Recording::start(level) {
            Ok(rec) => {
                self.voice.recording = Some(rec);
                self.voice.levels = std::iter::repeat_n(0.0, BARS).collect();
                self.voice.since = Some(std::time::Instant::now());
                self.composer.notice = None;
            }
            Err(why) => {
                self.composer.notice = Some(format!("The microphone could not start: {why}."))
            }
        }
    }

    /// Fetches the speech model, its progress shown in Settings. Files already here are kept, so
    /// a download stopped part way goes on from the file it was on.
    pub fn download_voice_model(&mut self) {
        let Some(dir) = model::dir() else {
            self.voice.model = Model::Failed("there is no data folder to keep it in".to_owned());
            return;
        };
        if matches!(self.voice.model, Model::Downloading(_)) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.voice.cancel = cancel.clone();
        self.voice.model = Model::Downloading(0);
        let mine = cancel.clone();
        self.spawn(
            move || {
                let step = model::total() / 200;
                let mut shown = 0;
                model::download(&dir, &cancel, &mut |done| {
                    if done >= shown + step {
                        shown = done;
                        let mine = cancel.clone();
                        crate::app::on_ui_thread(move |s| {
                            if Arc::ptr_eq(&s.voice.cancel, &mine)
                                && matches!(s.voice.model, Model::Downloading(_))
                            {
                                s.voice.model = Model::Downloading(done);
                            }
                        });
                    }
                })
            },
            move |s, result| {
                // A download stopped, or since replaced by another, has nothing more to say.
                if !Arc::ptr_eq(&s.voice.cancel, &mine) || mine.load(Ordering::Relaxed) {
                    return;
                }
                s.voice.model = match result {
                    Ok(()) => Model::Ready,
                    Err(why) => Model::Failed(why),
                };
            },
        );
    }

    /// Stops a download under way; the files it finished stay for the next one.
    pub fn cancel_voice_download(&mut self) {
        self.voice.cancel.store(true, Ordering::Relaxed);
        if matches!(self.voice.model, Model::Downloading(_)) {
            self.voice.model = Model::Missing;
        }
    }

    /// Deletes the speech model from this computer. Voice notes stay on if they were: the next
    /// turn on, or "Download" in Settings, fetches it again.
    pub fn delete_voice_model(&mut self) {
        self.cancel_voice_download();
        self.voice.hang_up();
        unload();
        let Some(dir) = model::dir() else {
            return;
        };
        self.voice.model = match model::remove(&dir) {
            Ok(()) => Model::Missing,
            Err(why) => Model::Failed(why),
        };
    }
}

#[cfg(test)]
thread_local! {
    /// What [`transcribe`] answers in this test thread instead of asking the model.
    pub static FAKE: std::cell::RefCell<Option<Result<String, String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Sound to turn into words: a file's bytes, or samples already at [`audio::RATE`].
enum Sound {
    File(Vec<u8>),
    Samples(Vec<f32>),
}

/// What the worker is asked.
enum Job {
    Transcribe(Sound, Sender<Result<String, String>>),
    Unload,
}

/// The worker's inbox, started on first use.
static WORKER: Mutex<Option<Sender<Job>>> = Mutex::new(None);

fn send(job: Job) -> bool {
    let Ok(mut worker) = WORKER.lock() else {
        return false;
    };
    let tx = worker.get_or_insert_with(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("oido-stt".into())
            .spawn(move || work(&rx))
            .map_or_else(|_| mpsc::channel().0, |_| tx)
    });
    if tx.send(job).is_ok() {
        return true;
    }
    // The worker is gone (it panicked); the next call starts another.
    *worker = None;
    false
}

/// The words spoken in `bytes` (any audio [`sniff`] knows), waiting for them. Blocks: call it off
/// the UI thread.
///
/// # Errors
///
/// No model, audio that cannot be read, no speech in it, or the model failing, in words.
pub fn transcribe(bytes: Vec<u8>) -> Result<String, String> {
    ask(Sound::File(bytes))
}

/// The words spoken in `samples` (mono, at 16 kHz), as [`transcribe`].
fn transcribe_samples(samples: Vec<f32>) -> Result<String, String> {
    ask(Sound::Samples(samples))
}

fn ask(sound: Sound) -> Result<String, String> {
    #[cfg(test)]
    if let Some(answer) = FAKE.with(|f| f.borrow().clone()) {
        return answer;
    }
    let (tx, rx) = mpsc::channel();
    if !send(Job::Transcribe(sound, tx)) {
        return Err("speech recognition is not running".to_owned());
    }
    rx.recv()
        .unwrap_or_else(|_| Err("speech recognition stopped".to_owned()))
}

/// Lets go of the loaded model now, before the files under it are deleted or when it is turned
/// off. Does nothing if none is loaded.
pub fn unload() {
    if WORKER.lock().is_ok_and(|w| w.is_some()) {
        send(Job::Unload);
    }
}

fn work(rx: &Receiver<Job>) {
    let mut engine: Option<Engine> = None;
    loop {
        match rx.recv_timeout(IDLE) {
            Ok(Job::Transcribe(sound, reply)) => {
                let samples = match sound {
                    Sound::File(bytes) => audio::decode(bytes),
                    Sound::Samples(samples) => Ok(samples),
                };
                let words = samples.and_then(|samples| {
                    if engine.is_none() {
                        engine = Some(Engine::load()?);
                    }
                    engine
                        .as_ref()
                        .map_or_else(|| Err("no model".to_owned()), |e| e.hear(&samples))
                });
                let _ = reply.send(words);
            }
            Ok(Job::Unload) | Err(RecvTimeoutError::Timeout) => engine = None,
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// The loaded model, and how to cut audio into pieces for it.
struct Engine {
    recognizer: OfflineRecognizer,
    vad: VadModelConfig,
}

impl Engine {
    fn load() -> Result<Engine, String> {
        let dir = model::dir()
            .filter(|d| model::installed(d))
            .ok_or("the speech model is not downloaded")?;
        Engine::from(&dir)
    }

    fn from(dir: &Path) -> Result<Engine, String> {
        let file = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());
        let threads = std::thread::available_parallelism()
            .map_or(MAX_THREADS, |n| n.get().min(MAX_THREADS)) as i32;
        let mut config = OfflineRecognizerConfig::default();
        let m = &mut config.model_config;
        m.transducer.encoder = file(model::ENCODER);
        m.transducer.decoder = file(model::DECODER);
        m.transducer.joiner = file(model::JOINER);
        m.tokens = file(model::TOKENS);
        m.model_type = Some("nemo_transducer".into());
        m.num_threads = threads;
        let recognizer =
            OfflineRecognizer::create(&config).ok_or("the speech model could not be loaded")?;
        let mut vad = VadModelConfig::default();
        let silero = &mut vad.silero_vad;
        silero.model = file(model::VAD);
        silero.threshold = 0.5;
        // Pieces cut on shorter pauses lose words at their edges (ADR-3).
        silero.min_silence_duration = 0.8;
        silero.min_speech_duration = 0.25;
        silero.max_speech_duration = 20.0;
        silero.window_size = WINDOW as i32;
        vad.sample_rate = audio::RATE as i32;
        vad.num_threads = 1;
        Ok(Engine { recognizer, vad })
    }

    /// The words in `samples` (mono, 16 kHz): cut into pieces where there is speech, each decoded
    /// on its own. A whole clip decoded at once can drop sentences (ADR-3).
    fn hear(&self, samples: &[f32]) -> Result<String, String> {
        let secs = samples.len() as f32 / audio::RATE as f32;
        let vad = VoiceActivityDetector::create(&self.vad, secs + 1.0)
            .ok_or("speech detection could not start")?;
        for chunk in samples.chunks(WINDOW) {
            vad.accept_waveform(chunk);
        }
        vad.flush();
        let mut words = Vec::new();
        while let Some(piece) = vad.front() {
            // One stream at a time: decoding many at once was slower, and it crashes when
            // handed none.
            let stream = self.recognizer.create_stream();
            stream.accept_waveform(audio::RATE as i32, piece.samples());
            self.recognizer.decode(&stream);
            if let Some(text) = stream.get_result().map(|r| r.text.trim().to_owned())
                && !text.is_empty()
            {
                words.push(text);
            }
            vad.pop();
        }
        if words.is_empty() {
            return Err("no speech was heard in it".to_owned());
        }
        Ok(words.join(" "))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// With the real model (about 670 MB) in the data folder, or `OIDO_STT_MODEL` pointing at
    /// one: `cargo test -- --ignored stt`.
    #[test]
    #[ignore = "needs the speech model downloaded"]
    fn a_voice_note_comes_out_as_its_words() {
        let dir = std::env::var_os("OIDO_STT_MODEL")
            .map(std::path::PathBuf::from)
            .or_else(model::dir)
            .unwrap();
        let engine = Engine::from(&dir).unwrap();
        let samples = audio::decode(include_bytes!("testdata/table.ogg").to_vec()).unwrap();
        let words = engine.hear(&samples).unwrap().to_lowercase();
        assert!(words.contains("table for two"), "{words}");
        assert!(
            engine.hear(&vec![0.0; 16_000]).is_err(),
            "silence has no words"
        );
    }

    /// Dictation's path: samples straight to the worker, with the model in the data folder.
    #[test]
    #[ignore = "needs the speech model downloaded"]
    fn dictated_samples_come_out_as_their_words() {
        let samples = audio::decode(include_bytes!("testdata/table.ogg").to_vec()).unwrap();
        let words = transcribe_samples(samples).unwrap().to_lowercase();
        assert!(words.contains("table for two"), "{words}");
    }

    #[test]
    fn with_no_model_a_voice_note_says_so_rather_than_crashing() {
        if model::dir().is_some_and(|d| model::installed(&d)) {
            return;
        }
        let why = transcribe(include_bytes!("testdata/table.ogg").to_vec()).unwrap_err();
        assert!(why.contains("not downloaded"), "{why}");
    }

    #[test]
    fn dictating_with_voice_notes_off_says_how_to_turn_them_on() {
        let mut app = App::new(None);
        app.voice.on = false;
        app.toggle_dictation();
        assert!(!app.voice.recording());
        let notice = app.composer.notice.clone().unwrap_or_default();
        assert!(
            notice.contains("turn on Voice notes in Settings"),
            "{notice}"
        );
    }

    #[test]
    fn voice_notes_are_off_until_turned_on() {
        let db = Store::in_memory(crate::vault::Vault::fixed([1; 32])).unwrap();
        assert!(!Voice::load(Some(&db)).on);
        db.set_setting(ON, &true).unwrap();
        assert!(Voice::load(Some(&db)).on);
        assert!(!Voice::load(None).on);
    }
}
