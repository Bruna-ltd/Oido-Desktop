# Voice notes

A voice note sent to a channel bot is turned into words on this computer, and the agent reads
the words. No audio leaves the machine. Status: **P1 + P2 built** (engine, Settings, channels;
2026-12-11). Not live-tested on a real bot yet. A spike in a scratch crate settled the runtime, the model and the gotchas.

## What the user sees

- **Settings → Voice notes**: off by default. Turning it on downloads the speech model
  (Parakeet TDT 0.6B v3, about 670 MB, once) with a progress bar. **Cancel** stops it and keeps
  the files already finished, so the next download picks up from there. **Delete** removes the
  model. Turning the switch off stops a download and keeps what is there. Until the model is there, a voice note gets today's answer (what can be read).
- **On a channel**: a voice note arrives and the bot shows "typing…" as usual. The agent gets
  `🎤 Voice note: <words>`, after the caption if there is one. The reply quotes the voice note
  like any other message. The channel log notes the voice note by its name; its words are in the
  agent's chat. The audio is not kept.
- **When it fails**: the person is told in words why (`⚠️ The voice note could not be turned into
  words: …`), and nothing goes to the agent. This is the same shape as a file that could not be read.
- **Dictating in the app**: the microphone by the message box. Click it to start (it turns into
  a stop button), click again to stop. What you said is written into the message at the caret,
  for you to read and send. With Voice notes off, a click says how to turn them on.
  `stt/mic.rs` runs PipeWire's `pw-record` (or ALSA's `arecord`), reading raw 16 kHz mono
  samples from its stdout until it is stopped, so no audio file is ever written. The samples go
  to the same worker as voice notes.
- **Languages**: the 25 Parakeet v3 knows, detected by itself: most European languages, including
  English, Greek, Russian, Ukrainian, Spanish, German and French. Others (Arabic, Turkish, Chinese…)
  come out wrong, not refused. That is said in Settings.

## Code

`src/stt/` owns speech to text: `model.rs` the files, `audio.rs` decoding, `mod.rs` the worker
and the Settings state (`App::voice`).

- **`Model`**: the pinned files (`encoder.int8.onnx`, `decoder.int8.onnx`, `joiner.int8.onnx`,
  `tokens.txt` from `csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8` at a fixed revision,
  plus `silero_vad_v5.onnx`), each with its size and sha256. They live in
  `store::data_dir()/models/parakeet-tdt-0.6b-v3-int8/`. The download uses `ureq` into
  `<name>.part`, checks the sha256 (`sha2`), then renames, so a cut-off download is never taken
  for a model. Progress reaches the Settings screen as messages.
- **Worker**: one thread owns the recognizer and the VAD. Jobs come in on a channel:
  `transcribe(name, bytes) -> Result<String, String>`, a blocking call that waits on a reply
  channel. The model loads on the first job (about 1.6 s). After 10 minutes with no job,
  `recv_timeout` drops it: it holds about 1.3 GB while loaded.
- **Decoding**: the bytes become mono `f32` samples at 16 kHz.
  - Everything goes through `symphonia` 0.6: Ogg, WAV, MP3, MP4/AAC, WebM.
  - Opus (Telegram and WhatsApp voice notes) is decoded by `symphonia-opus`, which is pure Rust.
  - Other formats are refused with a reason.
  - Resampling uses sherpa-onnx's own resampler (`sherpa_onnx::LinearResampler`).
- **Recognising**: Silero VAD v5 (threshold 0.5, minimum silence 0.8 s, minimum speech 0.25 s,
  maximum speech 20 s) cuts the audio into speech pieces. Each piece is decoded on its own,
  in order, and the texts are joined with spaces. No speech found means
  `Err("no speech was heard")`.
- **Limits**: 15 minutes of audio at most (about 30 s of work). The 20 MB intake limits the
  channels already have stay.

**Channels.** Each adapter fetches a voice note's bytes on its own thread, like any file, as a
`Picture` named for it (`voice-note-<id>.ogg`). `App::hear` sees that the file is audio
(`stt::sniff`). With Voice notes off, or no model, it says how to turn them on. Otherwise it hands
the bytes to `stt::transcribe` through `App::spawn`, so the UI thread never waits. When the words
come back, the message goes on as usual (`channel_prompt`: intake guardrails, then
`channel_ask`) with `🎤 Voice note: …` after the caption. A failure is said in words, quoting the
note, and nothing goes to the agent.

| Channel | Today | Change |
|---|---|---|
| Telegram | `Message` reads `photo`, `document` | `voice` and `audio` added; `picture_file()` returns them, so `fetch_pictures` fetches them |
| WhatsApp | `audio_message` only counted as "sent something" | fetched with the existing `fetch` |
| Slack | first file of any kind fetched | nothing; clips arrive as files |

`READABLE_VOICE` lists voice notes as readable while the feature is ready. `VOICE_OFF` tells
the person to turn it on in Settings.

## ADRs

**ADR-1: local, through the official `sherpa-onnx` crate.**
The crate is k2-fsa's, Apache-2.0, and wraps the C API. It links statically by default, and its
build downloads prebuilt libraries (`SHERPA_ONNX_LIB_DIR` points at local ones for offline or CI
builds). The spike gave a 40 MB binary needing only libstdc++/libc, and ~28× realtime on 4
threads (Ryzen 7 8845HS). One runtime also gives VAD now and TTS (Supertonic) later.
*Rejected:*
- `transcribe-rs` and `parakeet-rs` (both on `ort`): no TTS or VAD in the same runtime, smaller
  user bases, and APIs still moving.
- Cloud first (Whisper over HTTP): audio leaves the machine and it costs per minute. It stays
  possible as a later fallback.
- openbot's code: PolyForm Noncommercial. Only its choices are reused.
*Cost:* the app binary grows by about 35 MB, and every platform's release build needs the
prebuilt library (Linux, macOS arm64/x64, Windows x64 are all published).

**ADR-2: Parakeet TDT 0.6B v3 int8, downloaded on demand.**
It handles European languages fast and well (the spike checked English and Spanish, with
punctuation and casing) and is CC-BY-4.0 (attribution goes in About).
*Rejected:*
- Whisper large-v3 turbo: covers the most languages, but it is 1.3 GB and slower.
- SenseVoice Small: 240 MB, but it covers Chinese/Japanese/Korean/Cantonese and English, not Europe.
*Cost:* 670 MB on disk, and a download to manage. That is why it is opt-in and not bundled.
Another model later is a second `Model` entry and a picker, not a redesign.

**ADR-3: VAD pieces, decoded one by one.**
The spike showed that a whole clip decoded at once silently drops whole sentences, and padding
with silence only sometimes helps. Pieces cut on 0.25 s of silence lose words at the edges;
cutting on 0.8 s, with Silero **v5**, does not (v4 still lost a word or two). `decode_multiple_streams` was about 2× slower than sequential
`decode`, and it **segfaults on an empty slice**. Sequential decoding makes that unreachable.

**ADR-4: one worker thread, unloads when idle.**
One owner means no locking around the recognizer, and jobs run one at a time, so two notes never
double the memory or fight for cores. 4 threads (`min(4, cores)`): in the spike, 6–8 were about
3× slower than 4. Unloading after 10 idle minutes gives back ~1.3 GB. Reloading costs ~1.6 s.

**ADR-5: transcribe from `App::hear`, through `App::spawn`.**
`App::hear` knows whether Voice notes is on and the model is there, and it already says things
back quoting the message. The adapter threads know neither. `App::spawn` runs the transcription
off the UI thread, and the rest of the message (guardrails, the agent) goes on in its callback.
The agent gets plain text, so nothing downstream (prompt, quote, guardrails, hooks) learns about
audio. A text sent just after a voice note can reach the agent first, by the second or so
transcription takes. That is accepted.
*Rejected:*
- On each adapter's thread before `channel_heard` (the first design): it would need a global
  for "on and ready", and a failure would read as "could not be fetched".
- In `Attachment::from_bytes`: it runs on the UI thread, so the app would freeze for seconds.
- A new `Heard` variant: every match on `Heard` would change for what is, in the end, text.

**ADR-6: decode Opus in pure Rust with `symphonia` 0.6 + `symphonia-opus` (MPL-2.0); no ffmpeg.**
Voice notes on Telegram and WhatsApp are Ogg Opus, and symphonia has no Opus decoder of its own.
`symphonia-opus` claims to pass all 120 IETF conformance runs. In the spike it decoded a 28 s note
in 18 ms, and the transcript was as good as the ffmpeg-decoded one. It needs symphonia 0.6, while
0.5 is in the tree through another crate, so two copies are linked (both small).
*Rejected:*
- `ogg` + `opus`: libopus, a C build.
- ffmpeg: not on every machine.

## Phases

**P1: engine and Settings.** `src/stt.rs`: the model list, download with sha256 and `.part`, the
worker with idle unload, decoding (Opus, Vorbis, WAV), the VAD and decoding the pieces. Settings
→ Voice notes: the toggle, download progress, delete, the language note. Checks:
- unit tests for decoding and resampling (a small Ogg Opus fixture), the empty-VAD guard, and
  sha256 refusing a bad file;
- an `#[ignore]` test that transcribes a short fixture with the real model and checks the words.

**P2: channels (built).** Telegram `voice`/`audio`, the WhatsApp `audio_message` fetch, the
audio branch in `App::hear`, failure and off messages, the `READABLE_VOICE` wording.
Checks: Telegram parsing tests, and `App::hear` tests with a fake transcriber (`stt::FAKE`):
words plus caption reach the agent with no audio attached, and off, failed or empty notes are
each said. Still to do: a live check, one voice note per channel.

**P3 (only if asked):**
- an audio file attached on the desktop, transcribed off the UI thread;
- cloud fallback through an OpenAI-compatible `/audio/transcriptions` with an existing provider
  key, for machines without the model;
- the agent replying with a voice note (Supertonic, on the same runtime).

## Risks

- **Release builds**: `sherpa-onnx-sys` downloads at build time. Pin the version, cache the
  archive in CI, and check macOS signing and notarisation with the static library inside.
- **Memory**: about 1.3 GB while loaded. Idle unload covers it. Machines with little memory are
  warned in Settings before the download.
- **Wrong language**: there is no refusal, only bad words. The agent sees them labelled as a
  voice note, so it can ask.
- **Upstream**: the segfault on an empty batch (ADR-3) is worth reporting to k2-fsa.
