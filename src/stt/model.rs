//! The speech model's files: where they live, whether they are all there, fetching them (each
//! checked against its sha256 before it is taken) and deleting them.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// The model's folder, under `models` in the data folder.
const DIR: &str = "parakeet-tdt-0.6b-v3-int8";

/// Where Parakeet's files are, at a fixed revision.
const PARAKEET: &str = "https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/resolve/2bda32ec70b097a55adaa07d9a7173915b43cc78";
/// Where Silero VAD is.
const SHERPA_MODELS: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models";

/// One file of the model, pinned: what it is called, where it comes from, its size and sha256.
pub struct File {
    pub name: &'static str,
    base: &'static str,
    bytes: u64,
    sha256: &'static str,
}

impl File {
    fn url(&self) -> String {
        format!("{}/{}", self.base, self.name)
    }
}

pub const ENCODER: &str = "encoder.int8.onnx";
pub const DECODER: &str = "decoder.int8.onnx";
pub const JOINER: &str = "joiner.int8.onnx";
pub const TOKENS: &str = "tokens.txt";
pub const VAD: &str = "silero_vad_v5.onnx";

/// Parakeet TDT 0.6B v3 (int8; NVIDIA, CC-BY-4.0), and Silero VAD v5 to cut audio into pieces.
const FILES: [File; 5] = [
    File {
        name: ENCODER,
        base: PARAKEET,
        bytes: 652_184_281,
        sha256: "acfc2b4456377e15d04f0243af540b7fe7c992f8d898d751cf134c3a55fd2247",
    },
    File {
        name: DECODER,
        base: PARAKEET,
        bytes: 11_845_275,
        sha256: "179e50c43d1a9de79c8a24149a2f9bac6eb5981823f2a2ed88d655b24248db4e",
    },
    File {
        name: JOINER,
        base: PARAKEET,
        bytes: 6_355_277,
        sha256: "3164c13fc2821009440d20fcb5fdc78bff28b4db2f8d0f0b329101719c0948b3",
    },
    File {
        name: TOKENS,
        base: PARAKEET,
        bytes: 93_939,
        sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
    },
    File {
        name: VAD,
        base: SHERPA_MODELS,
        bytes: 2_313_101,
        sha256: "6b99cbfd39246b6706f98ec13c7c50c6b299181f2474fa05cbc8046acc274396",
    },
];

/// The model's folder; `None` with no data folder (a database in memory).
pub fn dir() -> Option<PathBuf> {
    crate::store::data_dir().map(|d| d.join("models").join(DIR))
}

/// How many bytes the whole model is.
pub fn total() -> u64 {
    FILES.iter().map(|f| f.bytes).sum()
}

/// Whether every file is in `dir` at its size. Each was checked against its sha256 when it was
/// fetched, and only then given its name.
pub fn installed(dir: &Path) -> bool {
    FILES.iter().all(|f| has(dir, f))
}

fn has(dir: &Path, f: &File) -> bool {
    fs::metadata(dir.join(f.name)).is_ok_and(|m| m.len() == f.bytes)
}

/// Fetches the files `dir` does not have yet. `progress` hears how many bytes of the whole model
/// are there so far. Stops when `cancel` is set.
///
/// # Errors
///
/// The network, the disk, a file that is not the one pinned, or being cancelled, in words.
pub fn download(
    dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("could not make {}: {e}", dir.display()))?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .user_agent(format!("oido-desktop/{}", crate::update::VERSION))
        .build()
        .into();
    let mut done = 0;
    for f in &FILES {
        if !has(dir, f) {
            let mut resp = agent
                .get(&f.url())
                .call()
                .map_err(|e| format!("could not download {}: {e}", f.name))?;
            let reader = resp.body_mut().with_config().limit(f.bytes + 1).reader();
            save(reader, f, dir, cancel, &mut |n| progress(done + n))?;
        }
        done += f.bytes;
        progress(done);
    }
    Ok(())
}

/// Writes `from` into `dir` as `<name>.part`, and names it `f.name` only once its size and
/// sha256 are the pinned ones: a cut-off or wrong file is never taken for the model.
fn save(
    mut from: impl Read,
    f: &File,
    dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let part = dir.join(format!("{}.part", f.name));
    let failed = |e: io::Error| format!("could not download {}: {e}", f.name);
    let mut out = fs::File::create(&part).map_err(failed)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    let mut got = 0u64;
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("the download was cancelled".to_owned());
        }
        let n = match from.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(failed(e)),
        };
        if let Err(e) = out.write_all(&buf[..n]) {
            break Err(failed(e));
        }
        hash.update(&buf[..n]);
        got += n as u64;
        progress(got);
    };
    let checked = result.and_then(|()| {
        let sum: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if got != f.bytes || sum != f.sha256 {
            return Err(format!(
                "{} is not the file expected (it may have changed upstream)",
                f.name
            ));
        }
        out.sync_all().map_err(failed)?;
        fs::rename(&part, dir.join(f.name)).map_err(failed)
    });
    if checked.is_err() {
        let _ = fs::remove_file(&part);
    }
    checked
}

/// Deletes the model's folder and everything in it.
///
/// # Errors
///
/// The disk, in words. A folder that is not there is not one.
pub fn remove(dir: &Path) -> Result<(), String> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("could not delete {}: {e}", dir.display())),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn tiny(sha256: &'static str) -> File {
        File {
            name: "tiny.bin",
            base: "",
            bytes: 5,
            sha256,
        }
    }

    // sha256("hello")
    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    #[test]
    fn a_file_is_taken_only_at_its_pinned_size_and_sha256() {
        let dir = tempfile_dir("stt-model-save");
        let never = AtomicBool::new(false);
        let mut seen = 0;
        save(&b"hello"[..], &tiny(HELLO), &dir, &never, &mut |n| seen = n).unwrap();
        assert_eq!(fs::read(dir.join("tiny.bin")).unwrap(), b"hello");
        assert_eq!(seen, 5);

        let wrong = save(
            &b"jello"[..],
            &tiny(HELLO),
            &dir.join("x"),
            &never,
            &mut |_| {},
        );
        assert!(wrong.is_err());
        let _ = fs::create_dir_all(dir.join("y"));
        let wrong = save(
            &b"jello"[..],
            &tiny(HELLO),
            &dir.join("y"),
            &never,
            &mut |_| {},
        );
        assert!(wrong.unwrap_err().contains("not the file expected"));
        assert!(
            fs::read_dir(dir.join("y")).unwrap().next().is_none(),
            "no .part left"
        );

        let stop = AtomicBool::new(true);
        let cut = save(
            &b"hello"[..],
            &tiny(HELLO),
            &dir.join("y"),
            &stop,
            &mut |_| {},
        );
        assert!(cut.unwrap_err().contains("cancelled"));
        assert!(fs::read_dir(dir.join("y")).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_model_is_installed_only_with_every_file_at_its_size() {
        let dir = tempfile_dir("stt-model-installed");
        assert!(!installed(&dir));
        for f in &FILES {
            let out = fs::File::create(dir.join(f.name)).unwrap();
            out.set_len(f.bytes).unwrap();
        }
        assert!(installed(&dir));
        fs::File::create(dir.join(VAD)).unwrap().set_len(1).unwrap();
        assert!(!installed(&dir));
        remove(&dir).unwrap();
        remove(&dir).unwrap();
        assert!(!dir.exists());
    }

    /// Over the network: the small pinned files (tokens and VAD) come down and pass their checks.
    /// `cargo test -- --ignored small_files`.
    #[test]
    #[ignore = "uses the network"]
    fn the_small_files_download_and_pass_their_checks() {
        let dir = tempfile_dir("stt-model-net");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        let never = AtomicBool::new(false);
        for f in FILES.iter().filter(|f| f.bytes < 5_000_000) {
            let mut resp = agent.get(&f.url()).call().unwrap();
            let reader = resp.body_mut().with_config().limit(f.bytes + 1).reader();
            save(reader, f, &dir, &never, &mut |_| {}).unwrap();
            assert!(has(&dir, f), "{}", f.name);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn tempfile_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
