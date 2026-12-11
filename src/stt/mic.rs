//! The microphone, for dictating into the composer: PipeWire's `pw-record` (or ALSA's `arecord`)
//! streams raw 16 kHz mono samples to us until it is stopped. No audio is kept.

use std::io::Read as _;
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;

use super::audio::{MAX_SECS, RATE};

/// The recorders tried, in order: the program and its arguments, each writing raw signed 16-bit
/// little-endian mono samples at [`RATE`] to stdout.
fn recorders() -> [(&'static str, Vec<String>); 2] {
    let rate = RATE.to_string();
    [
        (
            "pw-record",
            [
                "--rate",
                &rate,
                "--channels",
                "1",
                "--format",
                "s16",
                "--raw",
                "-",
            ]
            .map(str::to_owned)
            .to_vec(),
        ),
        (
            "arecord",
            [
                "-q", "-f", "S16_LE", "-r", &rate, "-c", "1", "-t", "raw", "-",
            ]
            .map(str::to_owned)
            .to_vec(),
        ),
    ]
}

/// How much is heard between two loudness readings: 50 ms of samples.
const LEVEL_BYTES: usize = RATE as usize / 20 * 2;

/// How loud `samples` are, from 0 (silence, -50 dB and below) to 1 (full scale).
fn loudness(samples: &[f32]) -> f32 {
    let mean = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
    let db = 10.0 * mean.max(1e-10).log10();
    ((db + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// A recording under way. Dropping it stops the recorder and throws away what it heard.
#[derive(Debug)]
pub struct Recording {
    child: Child,
    reader: Option<JoinHandle<Vec<u8>>>,
}

impl Recording {
    /// Starts recording from the default microphone.
    ///
    /// # Errors
    ///
    /// No recorder on this computer, or it could not start, in words.
    pub fn start(level: impl Fn(f32) + Send + 'static) -> Result<Recording, String> {
        for (program, args) in recorders() {
            let Ok(mut child) = Command::new(program)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            let Some(mut out) = child.stdout.take() else {
                let _ = child.kill();
                continue;
            };
            let reader = std::thread::spawn(move || {
                // Past the longest audio heard, the rest is not kept.
                let most = MAX_SECS as usize * RATE as usize * 2;
                let mut bytes = Vec::new();
                let mut buf = vec![0; LEVEL_BYTES];
                let mut since = 0;
                while let Ok(n) = out.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if bytes.len() < most {
                        bytes.extend_from_slice(&buf[..n]);
                    }
                    since += n;
                    if since >= LEVEL_BYTES && bytes.len() >= LEVEL_BYTES {
                        since = 0;
                        level(loudness(&samples(&bytes[bytes.len() - LEVEL_BYTES..])));
                    }
                }
                bytes
            });
            return Ok(Recording {
                child,
                reader: Some(reader),
            });
        }
        Err("no microphone recorder was found (pw-record or arecord)".to_owned())
    }

    /// Stops recording, and gives what was heard as samples at [`RATE`].
    pub fn stop(mut self) -> Vec<f32> {
        self.end();
        let bytes = self
            .reader
            .take()
            .and_then(|r| r.join().ok())
            .unwrap_or_default();
        samples(&bytes)
    }

    fn end(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.end();
    }
}

/// Raw signed 16-bit little-endian samples as `f32` in -1..1.
fn samples(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_samples_come_out_scaled_and_a_cut_off_byte_is_dropped() {
        let raw = [0x00, 0x00, 0xFF, 0x7F, 0x00, 0x80, 0x01];
        let s = samples(&raw);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0], 0.0);
        assert!((s[1] - 1.0).abs() < 0.001);
        assert_eq!(s[2], -1.0);
    }

    #[test]
    fn silence_reads_as_nothing_and_a_loud_voice_as_nearly_full() {
        assert_eq!(loudness(&[0.0; 800]), 0.0);
        assert_eq!(loudness(&[]), 0.0);
        let loud: Vec<f32> = (0..800)
            .map(|i| if i % 2 == 0 { 0.7 } else { -0.7 })
            .collect();
        assert!(loudness(&loud) > 0.9);
        let quiet = vec![0.01; 800];
        assert!(
            (0.1..0.3).contains(&loudness(&quiet)),
            "{}",
            loudness(&quiet)
        );
    }
}
