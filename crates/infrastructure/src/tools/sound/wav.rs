//! WAV output: 16-bit PCM, little-endian, written by hand.
//!
//! No audio crate on purpose. A WAV file is a 44-byte RIFF header followed by
//! interleaved samples, and writing those bytes directly keeps the dependency
//! list short and makes the format auditable in one screen.
//!
//! Samples arrive as `f64` in roughly -1..1 and are clamped before conversion:
//! a sum of many partials can exceed full scale, and wrapping that into int16
//! would produce a loud click instead of a soft ceiling.

/// Standard PCM format tag: every codec wants to see this number.
const FORMAT_PCM: u16 = 1;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
/// `fmt ` chunk size for PCM (16 bytes of fixed fields, no extension).
const FMT_CHUNK_SIZE: u32 = 16;
/// Full-scale positive amplitude for int16 output.
const FULL_SCALE: f64 = 32_767.0;

/// Encode mono `f64` samples as a complete WAV file in memory.
///
/// Values outside -1..1 are clamped, not wrapped. NaN and infinity are treated
/// as silence rather than written as garbage, so a degenerate render produces a
/// quiet file instead of an unplayable one.
pub fn encode_wav(samples: &[f64], sample_rate: u32) -> anyhow::Result<Vec<u8>> {
    let frames = samples.len() as u32;
    let data_bytes = frames * u32::from(BITS_PER_SAMPLE / 8);
    // RIFF size is everything after the size field itself.
    let riff_bytes = 36u32 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_bytes.to_le_bytes());
    out.extend_from_slice(b"WAVE");

    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&FMT_CHUNK_SIZE.to_le_bytes());
    out.extend_from_slice(&FORMAT_PCM.to_le_bytes());
    out.extend_from_slice(&CHANNELS.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    // Byte rate = sample_rate * channels * bytes_per_sample.
    let byte_rate = sample_rate * u32::from(CHANNELS) * bytes_per_sample();
    out.extend_from_slice(&byte_rate.to_le_bytes());
    // Block align = channels * bytes_per_sample. Two bytes, not four: this is
    // the field that makes the header exactly 44 bytes long.
    let block_align = u32::from(CHANNELS) * bytes_per_sample();
    out.extend_from_slice(&(block_align as u16).to_le_bytes());
    out.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());

    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&to_int16(*sample).to_le_bytes());
    }
    anyhow::ensure!(
        out.len() == 44 + data_bytes as usize,
        "WAV encoding produced {} bytes, expected {}",
        out.len(),
        44 + data_bytes as usize
    );
    Ok(out)
}

/// Map one sample onto int16, clamping at full scale.
fn to_int16(sample: f64) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let clamped = sample.clamp(-1.0, 1.0);
    (clamped * FULL_SCALE).round() as i16
}

/// Bytes per sample, derived from the bit depth so the two can never drift.
fn bytes_per_sample() -> u32 {
    u32::from(BITS_PER_SAMPLE) / 8
}

/// Parse a WAV back into `(samples, sample_rate)`.
///
/// Used by the tool's `inspect` action so a render can be verified by reading it
/// back — the only honest way to prove a file is what it claims to be. Accepts
/// 8/16/24/32-bit PCM and 32-bit float, mono or stereo (downmixed), and skips
/// unknown chunks such as `LIST` metadata.
pub fn decode_wav(bytes: &[u8]) -> anyhow::Result<(Vec<f64>, u32)> {
    anyhow::ensure!(
        bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "not a RIFF/WAVE file — the first 12 bytes must be 'RIFF', a size and 'WAVE'"
    );

    let mut offset = 12usize;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut bits = 0u16;
    let mut format = 0u16;
    let mut data: Option<&[u8]> = None;

    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = read_u32(bytes, offset + 4)? as usize;
        let body_start = offset + 8;
        // Chunks are word-aligned; an odd size is followed by one pad byte.
        let body_end = body_start.saturating_add(size).min(bytes.len());
        match id {
            b"fmt " => {
                anyhow::ensure!(
                    body_end - body_start >= 16,
                    "the 'fmt ' chunk is truncated ({size} bytes)"
                );
                format = read_u16(bytes, body_start)?;
                channels = read_u16(bytes, body_start + 2)?;
                sample_rate = read_u32(bytes, body_start + 4)?;
                bits = read_u16(bytes, body_start + 14)?;
            }
            b"data" => data = Some(&bytes[body_start..body_end]),
            _ => {}
        }
        offset = body_end + (size % 2);
    }

    anyhow::ensure!(
        data.is_some(),
        "no 'data' chunk found — the file has no samples in it"
    );
    anyhow::ensure!(
        channels > 0,
        "the 'fmt ' chunk reports 0 channels — the file is malformed"
    );
    anyhow::ensure!(
        bits > 0,
        "the 'fmt ' chunk reports 0 bits per sample — the file is malformed"
    );
    let data = data.unwrap();
    let samples = decode_samples(data, format, bits, channels)?;
    anyhow::ensure!(
        !samples.is_empty(),
        "the 'data' chunk holds no complete samples"
    );
    Ok((samples, sample_rate))
}

/// Convert a PCM/float payload to mono `f64` in -1..1.
fn decode_samples(data: &[u8], format: u16, bits: u16, channels: u16) -> anyhow::Result<Vec<f64>> {
    let bytes_per_sample = (u32::from(bits) / 8) as usize;
    anyhow::ensure!(
        bytes_per_sample >= 1,
        "{bits} bits per sample is not a width this reader knows"
    );
    let frame_bytes = bytes_per_sample * usize::from(channels);
    anyhow::ensure!(
        frame_bytes > 0,
        "frame size overflowed — {bits} bits x {channels} channels"
    );
    let frames = data.len() / frame_bytes;
    let mut out = Vec::with_capacity(frames);

    for frame in 0..frames {
        // Stereo (and beyond) is downmixed by averaging, which is what a
        // listener hears as "the same sound" without caring about width.
        let mut sum = 0.0;
        for channel in 0..u32::from(channels) as usize {
            let at = frame * frame_bytes + channel * bytes_per_sample;
            let slice = &data[at..at + bytes_per_sample];
            sum += match format {
                1 => pcm_sample(slice)?,
                3 => f32_sample(slice)?,
                other => anyhow::bail!(
                    "WAV format tag {other} is not supported — this reader handles PCM (1) and IEEE float (3)"
                ),
            };
        }
        out.push(sum / u32::from(channels) as f64);
    }
    Ok(out)
}

/// Signed integer sample of any width 1..4 bytes, normalized to -1..1.
fn pcm_sample(slice: &[u8]) -> anyhow::Result<f64> {
    let raw = match slice.len() {
        1 => i8::from_le_bytes([slice[0]]) as i64,
        2 => i16::from_le_bytes([slice[0], slice[1]]) as i64,
        3 => {
            // 24-bit signed: build the 3 bytes into the low half of an i32, then
            // sign-extend from bit 23. Padding the top byte with 0x00 is wrong —
            // 0x800000 (-1.0) would read as +8388608 instead.
            let value = i32::from_le_bytes([slice[0], slice[1], slice[2], 0]);
            let sign_extended = if value & 0x0080_0000 != 0 {
                value | !0x00FF_FFFF
            } else {
                value
            };
            i64::from(sign_extended)
        }
        4 => i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as i64,
        other => anyhow::bail!("unexpected PCM width of {other} bytes"),
    };
    let scale = match slice.len() {
        1 => 128.0,
        2 => 32_768.0,
        3 => 8_388_608.0,
        _ => 2_147_483_648.0,
    };
    Ok(raw as f64 / scale)
}

/// 32-bit IEEE float sample, already in -1..1.
fn f32_sample(slice: &[u8]) -> anyhow::Result<f64> {
    let value = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
    anyhow::ensure!(
        value.is_finite(),
        "a float sample is NaN or infinite — the file is corrupt"
    );
    Ok(value as f64)
}

fn read_u16(bytes: &[u8], at: usize) -> anyhow::Result<u16> {
    anyhow::ensure!(
        at + 2 <= bytes.len(),
        "reading a u16 at offset {at} runs past the end of the file ({} bytes)",
        bytes.len()
    );
    Ok(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

fn read_u32(bytes: &[u8], at: usize) -> anyhow::Result<u32> {
    anyhow::ensure!(
        at + 4 <= bytes.len(),
        "reading a u32 at offset {at} runs past the end of the file ({} bytes)",
        bytes.len()
    );
    Ok(u32::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_is_the_standard_44_bytes() {
        let wav = encode_wav(&[0.0; 10], 44_100).unwrap();
        assert_eq!(wav.len(), 44 + 20);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        // RIFF size = 36 + payload.
        assert_eq!(read_u32(&wav, 4).unwrap(), 36 + 20);
        assert_eq!(read_u32(&wav, 40).unwrap(), 20);
    }

    #[test]
    fn the_header_carries_the_format_fields() {
        let wav = encode_wav(&[0.0; 4], 48_000).unwrap();
        assert_eq!(read_u16(&wav, 20).unwrap(), 1, "PCM tag");
        assert_eq!(read_u16(&wav, 22).unwrap(), 1, "mono");
        assert_eq!(read_u32(&wav, 24).unwrap(), 48_000, "sample rate");
        // 48000 * 1 * 2 bytes.
        assert_eq!(read_u32(&wav, 28).unwrap(), 96_000, "byte rate");
        assert_eq!(read_u16(&wav, 34).unwrap(), 16, "bits");
    }

    /// Full scale must clamp, not wrap: a loud sum has to stay a loud tone.
    #[test]
    fn loud_samples_clamp_instead_of_wrapping() {
        let wav = encode_wav(&[2.0, -2.0, 1.0, -1.0], 44_100).unwrap();
        let first = i16::from_le_bytes([wav[44], wav[45]]);
        let second = i16::from_le_bytes([wav[46], wav[47]]);
        assert_eq!(first, 32_767, "clamped high, got {first}");
        assert_eq!(second, -32_767, "clamped low, got {second}");
    }

    #[test]
    fn non_finite_samples_become_silence() {
        let wav = encode_wav(&[f64::NAN, f64::INFINITY, f64::NEG_INFINITY], 44_100).unwrap();
        for at in [44, 46, 48] {
            let value = i16::from_le_bytes([wav[at], wav[at + 1]]);
            assert_eq!(value, 0, "offset {at} should be silent, got {value}");
        }
    }

    /// The round-trip is the acceptance test: what goes in comes back out.
    #[test]
    fn samples_round_trip_through_the_encoder_and_decoder() {
        let original: Vec<f64> = (0..100).map(|i| (i as f64 / 99.0) * 2.0 - 1.0).collect();
        let wav = encode_wav(&original, 44_100).unwrap();
        let (decoded, rate) = decode_wav(&wav).unwrap();
        assert_eq!(rate, 44_100);
        assert_eq!(decoded.len(), original.len());
        // 16-bit quantization is about 1.5e-5 per sample.
        for (a, b) in original.iter().zip(&decoded) {
            assert!((a - b).abs() < 1e-4, "{a} came back as {b}");
        }
    }

    /// Silence is a legal file and must survive the round-trip.
    #[test]
    fn silence_round_trips() {
        let wav = encode_wav(&[0.0; 8], 8_000).unwrap();
        let (decoded, rate) = decode_wav(&wav).unwrap();
        assert_eq!(rate, 8_000);
        assert!(decoded.iter().all(|s| s.abs() < 1e-6));
    }

    /// A file with metadata chunks must still find its samples.
    #[test]
    fn unknown_chunks_are_skipped() {
        let wav = encode_wav(&[0.5, -0.5], 44_100).unwrap();
        // Splice a LIST chunk in before the data chunk.
        let list: Vec<u8> = b"LIST".to_vec();
        let mut patched = Vec::new();
        patched.extend_from_slice(&wav[..12]);
        patched.extend_from_slice(&list);
        patched.extend_from_slice(&4u32.to_le_bytes());
        patched.extend_from_slice(b"INFO");
        // RIFF size grows by the whole chunk (8 + 4).
        let riff = read_u32(&patched, 4).unwrap() + 12;
        patched[4..8].copy_from_slice(&riff.to_le_bytes());
        patched.extend_from_slice(&wav[12..]);
        let (decoded, rate) = decode_wav(&patched).unwrap();
        assert_eq!(rate, 44_100);
        assert_eq!(decoded.len(), 2);
        assert!(decoded[0] > 0.4, "{}", decoded[0]);
    }

    /// 24-bit PCM is the width most recordings actually use.
    #[test]
    fn twenty_four_bit_pcm_decodes() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        // 36 (rest of header) + 3 data bytes.
        bytes.extend_from_slice(&39u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&44_100u32.to_le_bytes());
        bytes.extend_from_slice(&88_200u32.to_le_bytes());
        bytes.extend_from_slice(&3u16.to_le_bytes());
        bytes.extend_from_slice(&24u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&3u32.to_le_bytes());
        // +1.0 in 24-bit signed is 0x7FFFFF (8388607), little-endian.
        bytes.extend_from_slice(&[0xFFu8, 0xFF, 0x7F]);
        let (decoded, _) = decode_wav(&bytes).unwrap();
        assert_eq!(decoded.len(), 1);
        assert!((decoded[0] - 1.0).abs() < 1e-6, "{}", decoded[0]);
    }

    /// Negative 24-bit values must sign-extend, not read as huge positives.
    #[test]
    fn twenty_four_bit_negative_pcm_sign_extends() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&39u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&44_100u32.to_le_bytes());
        bytes.extend_from_slice(&132_300u32.to_le_bytes());
        bytes.extend_from_slice(&3u16.to_le_bytes());
        bytes.extend_from_slice(&24u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&3u32.to_le_bytes());
        // -1.0 in 24-bit signed is 0x800000 (-8388608), little-endian.
        bytes.extend_from_slice(&[0x00u8, 0x00, 0x80]);
        let (decoded, _) = decode_wav(&bytes).unwrap();
        assert!(decoded[0] < -0.99, "{}", decoded[0]);
    }

    /// 32-bit float is what most DAWs export.
    #[test]
    fn float_wav_decodes() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&3u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&44_100u32.to_le_bytes());
        bytes.extend_from_slice(&176_400u32.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&0.5f32.to_le_bytes());
        let (decoded, _) = decode_wav(&bytes).unwrap();
        assert!((decoded[0] - 0.5).abs() < 1e-6, "{}", decoded[0]);
    }

    /// Stereo is downmixed, so a listener hears the average.
    #[test]
    fn stereo_is_downmixed_to_mono() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&48u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&44_100u32.to_le_bytes());
        bytes.extend_from_slice(&176_400u32.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        // Left +1.0, right -1.0: the average is silence.
        bytes.extend_from_slice(&32_767i16.to_le_bytes());
        bytes.extend_from_slice(&(-32_767i16).to_le_bytes());
        let (decoded, _) = decode_wav(&bytes).unwrap();
        assert_eq!(decoded.len(), 1);
        assert!(decoded[0].abs() < 1e-3, "{}", decoded[0]);
    }

    #[test]
    fn a_non_riff_file_is_refused_by_name() {
        let err = decode_wav(b"this is not audio at all")
            .unwrap_err()
            .to_string();
        assert!(err.contains("RIFF"), "{err}");
    }

    #[test]
    fn a_file_without_samples_is_refused() {
        let mut bytes = b"RIFF\0\0\0\0WAVE".to_vec();
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 16]);
        let err = decode_wav(&bytes).unwrap_err().to_string();
        assert!(err.contains("data"), "{err}");
    }

    /// A header cut off mid-way must fail closed instead of reading out of bounds.
    #[test]
    fn a_truncated_header_is_refused() {
        let wav = encode_wav(&[0.0; 4], 44_100).unwrap();
        // 20 bytes lands inside the 'fmt ' chunk, before the sample rate.
        let err = decode_wav(&wav[..20]).unwrap_err().to_string();
        assert!(!err.is_empty(), "a 20-byte file must not decode");
    }

    #[test]
    fn an_unsupported_format_tag_names_what_is_supported() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&7u16.to_le_bytes()); // ulaw
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&44_100u32.to_le_bytes());
        bytes.extend_from_slice(&88_200u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 2]);
        let err = decode_wav(&bytes).unwrap_err().to_string();
        assert!(
            err.contains("ulaw") || err.contains("7 is not supported"),
            "{err}"
        );
        assert!(err.contains("float"), "{err}");
    }
}
