//! Audio someone sent, as the samples the model hears: mono, 16 kHz, `f32`. Ogg Opus (Telegram's
//! and WhatsApp's voice notes), Vorbis, WAV, MP3, and AAC in MP4 or WebM, all decoded in Rust.

use std::io::Cursor;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// The rate the model hears at.
pub const RATE: u32 = 16_000;
/// The longest audio turned into words, in seconds (about 30 s of work).
pub const MAX_SECS: u32 = 15 * 60;

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "channels sniff voice notes in P2")
)]
/// Whether `bytes` look like audio, by their first bytes: Ogg, WAV, MP3, MP4/M4A, WebM.
pub fn sniff(bytes: &[u8]) -> bool {
    let at = |i: usize, magic: &[u8]| bytes.get(i..i + magic.len()) == Some(magic);
    at(0, b"OggS")
        || (at(0, b"RIFF") && at(8, b"WAVE"))
        || at(0, b"ID3")
        || (bytes.len() > 1 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0)
        || (at(4, b"ftyp") && (at(8, b"M4A ") || at(8, b"mp42") || at(8, b"isom")))
        || at(0, &[0x1A, 0x45, 0xDF, 0xA3])
}

/// `bytes` decoded, mixed down to mono and resampled to [`RATE`].
///
/// # Errors
///
/// A format or codec that cannot be read, or audio longer than [`MAX_SECS`], in words.
pub fn decode(bytes: Vec<u8>) -> Result<Vec<f32>, String> {
    let (samples, rate) = mono(bytes)?;
    if rate == RATE {
        return Ok(samples);
    }
    let resampler = sherpa_onnx::LinearResampler::create(rate as i32, RATE as i32)
        .ok_or("its sample rate cannot be converted")?;
    Ok(resampler.resample(&samples, true))
}

/// `bytes` decoded and mixed down to mono, at their own rate.
fn mono(bytes: Vec<u8>) -> Result<(Vec<f32>, u32), String> {
    let unreadable = |e: Error| format!("this audio cannot be read ({e})");
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &Hint::new(),
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(unreadable)?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or("it has no sound in it")?
        .clone();
    let Some(CodecParameters::Audio(params)) = &track.codec_params else {
        return Err("it has no sound in it".to_owned());
    };
    let mut codecs = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut codecs);
    codecs.register_audio_decoder_at_tier::<symphonia_opus::OpusDecoder>(Tier::Fallback);
    let mut decoder = codecs
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(unreadable)?;
    let mut out = Vec::new();
    let mut frame = Vec::new();
    let mut rate = 0;
    loop {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            // Some files end without saying so.
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(unreadable(e)),
        };
        if packet.track_id != track.id {
            continue;
        }
        let buf = match decoder.decode(&packet) {
            Ok(buf) => buf,
            // A damaged packet is skipped, as players do.
            Err(Error::DecodeError(_)) => continue,
            Err(e) => return Err(unreadable(e)),
        };
        rate = buf.spec().rate();
        let channels = buf.spec().channels().count().max(1);
        frame.clear();
        buf.copy_to_vec_interleaved(&mut frame);
        out.extend(
            frame
                .chunks(channels)
                .map(|c| c.iter().sum::<f32>() / channels as f32),
        );
        if out.len() as u64 > u64::from(MAX_SECS) * u64::from(rate) {
            return Err(format!("it is longer than {} minutes", MAX_SECS / 60));
        }
    }
    if out.is_empty() || rate == 0 {
        return Err("it has no sound in it".to_owned());
    }
    Ok((out, rate))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// `secs` of a 440 Hz tone at `rate`, as a 16-bit stereo WAV.
    fn wav(rate: u32, secs: u32) -> Vec<u8> {
        let frames = rate * secs;
        let data: Vec<u8> = (0..frames)
            .flat_map(|i| {
                let s = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 8000.0)
                    as i16;
                [s.to_le_bytes(), s.to_le_bytes()].concat()
            })
            .collect();
        let mut w = Vec::new();
        w.extend(b"RIFF");
        w.extend((36 + data.len() as u32).to_le_bytes());
        w.extend(b"WAVEfmt ");
        w.extend(16u32.to_le_bytes());
        w.extend(1u16.to_le_bytes());
        w.extend(2u16.to_le_bytes());
        w.extend(rate.to_le_bytes());
        w.extend((rate * 4).to_le_bytes());
        w.extend(4u16.to_le_bytes());
        w.extend(16u16.to_le_bytes());
        w.extend(b"data");
        w.extend((data.len() as u32).to_le_bytes());
        w.extend(data);
        w
    }

    #[test]
    fn a_stereo_wav_at_any_rate_comes_out_mono_at_16_khz() {
        let samples = decode(wav(48_000, 2)).unwrap();
        let expected = 2 * RATE as usize;
        assert!(samples.len().abs_diff(expected) < 100, "{}", samples.len());
        assert!(samples.iter().any(|s| s.abs() > 0.1));
        assert_eq!(decode(wav(16_000, 1)).unwrap().len(), RATE as usize);
    }

    #[test]
    fn an_ogg_opus_voice_note_is_decoded() {
        let bytes = include_bytes!("testdata/table.ogg").to_vec();
        assert!(sniff(&bytes));
        let samples = decode(bytes).unwrap();
        let secs = samples.len() as f32 / RATE as f32;
        assert!((1.5..6.0).contains(&secs), "{secs}");
    }

    #[test]
    fn what_is_not_audio_is_not_taken_for_it() {
        assert!(!sniff(b"%PDF-1.7"));
        assert!(!sniff(b"\x89PNG\r\n"));
        assert!(!sniff(b"hi"));
        assert!(sniff(&wav(8_000, 1)));
        assert!(decode(b"not audio at all".to_vec()).is_err());
    }
}
