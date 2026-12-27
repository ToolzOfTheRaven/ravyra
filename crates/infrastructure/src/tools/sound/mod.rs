//! The `sound` tool: additive synthesis straight into a WAV file.
//!
//! One tool with four actions, matching `journal` and `internet`: one name to
//! remember, and a schema short enough not to compete with the identity blocks.
//!
//! The premise is the module's justification — every sound is a sum of sines, so
//! the way to make one is to say which sines. A caller can name a [`Preset`],
//! hand over a raw [`Partial`] stack, or ask for a classic waveform and get its
//! Fourier coefficients. All three paths land in the same renderer.
//!
//! [`mix`] is the same idea one level up: a track is a sum of *files* rather
//! than a sum of sines, and it is written as arithmetic on samples for the same
//! reason — auditable in one screen.
//!
//! [`sequence`] goes one rung further: a *song*. Stems, a tempo, a chord
//! progression that cycles per bar, sections that say what plays where, and a
//! drum grid on the sixteenth-note pulse. `mix` places files at offsets the
//! caller computed; `sequence` computes them from the tempo.
//!
//! [`cochlea`] runs the whole thing backwards. Everything above answers "which
//! sines make this sound" because it was *told*; the cochlea asks a signal what
//! it is, through a bank of ERB-spaced auditory filters laid out the way the
//! basilar membrane lays them out. Synthesis and analysis are the same physics
//! pointed in opposite directions, so they live in one tool.

pub mod cochlea;
pub mod mix;
pub mod preset;
pub mod sequence;
pub mod synth;
pub mod wav;

#[allow(unused_imports)]
pub use cochlea::Cochlea;

use anyhow::Context as _;
use preset::{PRESETS, Preset};
use serde_json::{Value, json};
use synth::{Curve, DEFAULT_SAMPLE_RATE, Envelope, NoiseSpec, Partial, Voice, Waveform};

/// Default output peak: loud, but with headroom so a sum of partials cannot
/// clip on the way out.
const DEFAULT_PEAK: f64 = 0.9;
/// Master fade-up on a mix. Short: a hard start is the caller's business, and a
/// long one would hide a click that ought to be fixed at the source.
const DEFAULT_FADE_IN: f64 = 0.05;
/// Master fade-down on a mix. Longer than the fade-up, because a track that
/// stops dead sounds like a broken file rather than a finished one.
const DEFAULT_FADE_OUT: f64 = 0.5;
/// Default fundamental for `wave` when the caller does not name a pitch.
const DEFAULT_FUNDAMENTAL: f64 = 440.0;
/// Ceiling on how many harmonics `wave` may expand to.
const MAX_HARMONICS: usize = 32;

/// JSON schema for the tool, injected into the system prompt.
pub fn schema() -> Value {
    json!({
        "tool": "sound",
        "description": "Create WAV audio files by additive synthesis — summing sine waves, because every sound is one. `render` builds a file from a `preset`, an explicit `partials` stack, or a classic `wave` (sine/square/saw/triangle) expanded into its harmonic series; shaped by an `envelope` (ADSR) and optionally mixed with `noise`. `mix` sums several already-rendered WAV files into one track, each with its own `gain`, `offset` and optional slow `pulse` (tremolo), with master fades — that is how a bed plus a lead becomes a piece. `presets` lists the named sounds. `inspect` reads a WAV back and reports its length, sample rate and peak, so a render can be verified instead of trusted. Deterministic: the same arguments produce the same bytes. Use this for tones, beeps, chimes, sweeps, noise textures, UI sounds, test signals, and layered tracks — anything short and synthetic. `sequence` arranges several stems into a song on a tempo — a chord progression cycled per bar, sections that say what plays where, and a drum grid — which is how a track becomes a piece. It is not a sampler: for a real recording, download it with `internet`. `analyze` runs the whole thing backwards — it decomposes a WAV through a bank of ERB-spaced auditory filters, the way the basilar membrane does, and reports the resulting cochleagram: energy per band per frame in dB plus a pitch track of each frame's loudest band. Use it to read what a sound actually contains instead of guessing from `inspect`'s single zero-crossing estimate.",
        "parameters": {
            "action": "string, default 'presets' — one of: render, mix, sequence, presets, inspect, analyze",
            "file_path": "string, required for render, inspect and analyze — the WAV path (relative to the working directory)",
            "preset": "string, for render — a named sound: beep, chime, bell, organ, pluck, laser, sweep, whoosh, rain, sub, thump, radio. Omit to use `partials` or `wave`.",
            "partials": "array, for render — explicit sine stack: [{freq, amp, glide_to?, phase?}, ...] (max 96). `glide_to` sweeps the pitch across the render; `amp` is added un-normalized (the output is peak-normalized).",
            "wave": "string, for render — sine, square, saw or triangle, expanded into its harmonic series. Square keeps odd 1/n harmonics, saw all 1/n, triangle odd 1/n² with alternating sign.",
            "fundamental": "number Hz, default 440 — pitch for `wave` or a preset that takes one",
            "harmonics": "integer, default 0 (all audible) — cap how many harmonics `wave` expands to",
            "noise": "object or number, for render — {amount, lowpass?, seed?}, or just the amount. `lowpass` 0..1 darkens the noise (0.2 = rumble, 1.0 = full hiss).",
            "envelope": "object, for render — {attack?, decay?, sustain?, release?} in seconds; sustain is a 0..1 level. Legs are scaled down automatically if they do not fit the duration.",
            "curve": "string, default 'linear' — 'linear' or 'exp' for the envelope ramps; 'exp' gives the fast-attack bell/drum shape",
            "duration": "number seconds, default 1.0 — length of the render (0.005..60)",
            "sample_rate": "integer Hz, default 44100 — 4000..192000",
            "peak": "number, default 0.9 — output peak in 0..1",
            "layers": "array, for mix — [{path, gain?, offset?, pulse?}, ...] (max 16). `path` is a WAV in the working directory, `gain` 0..10 (default 1), `offset` seconds of silence before it starts (default 0), `pulse` {rate, depth?} a slow tremolo in Hz (default depth 0.5). All layers must share one sample rate.",
            "fade_in": "number seconds, default 0.05, for mix — master fade-up at the start",
            "fade_out": "number seconds, default 0.5, for mix — master fade-down at the end",
            "chords": "array, for sequence — one entry per chord, cycled once per bar: [{pad, bass, arp?}, ...]. `pad` and `bass` are WAV stems for that chord; `arp` is a list of frequencies in Hz the lead is pitch-shifted onto.",
            "kit": "object, for sequence — the drum stems: {kick?, snare?, hat?, open_hat?}, each a WAV of one rendered hit. At least one voice is required; the ones you leave out simply never play.",
            "lead": "object, for sequence — {path, reference_hz?}: the WAV the arp is built from, and the pitch it was rendered at (default 440) so arp notes are ratios against it.",
            "sections": "array, for sequence — [{bars, pad_gain?, bass?, drums?, arp_steps?, arp_gain?, lowpass?}, ...], in order. `bars` is required and the sections must add up to `bars` exactly. Omit for the reference arrangement: a filtered intro, the bass entering, the groove, an arp-only breakdown, the main arp, and a closing bar (25 bars, 60s at 100 BPM).",
            "bpm": "number, for sequence, default 100 — tempo in BPM (20..300); one 4/4 bar is 240/bpm seconds",
            "bars": "integer, for sequence, default 25 — total length in bars (1..512)",
            "bands": "integer, for analyze, default 48 — number of auditory filters (8..256). Bands are spaced on the ERB scale, so resolution is equal in pitch at every frequency, unlike a linear spectrogram.",
            "frame": "integer, for analyze, default 1024 — analysis frame in samples (64..8192), zero-padded internally so no band starves. Longer = finer pitch resolution, coarser time resolution."
        }
    })
}

/// Dispatch one `sound` call.
pub fn run(ctx: &crate::tools::ToolContext, call: &Value) -> anyhow::Result<Value> {
    match call["action"].as_str().unwrap_or("presets") {
        "presets" => Ok(presets_action()),
        "render" => render_action(ctx, call),
        "mix" => mix_action(ctx, call),
        "sequence" => sequence_action(ctx, call),
        "inspect" => inspect_action(ctx, call),
        "analyze" => analyze_action(ctx, call),
        other => anyhow::bail!(
            "unknown sound action: '{other}'. Available: render, mix, sequence, presets, inspect, analyze."
        ),
    }
}

/// The named sounds, with what each one is.
fn presets_action() -> Value {
    json!({
        "ok": true,
        "presets": PRESETS.iter().map(|preset| json!({
            "name": preset.slug(),
            "description": preset.blurb(),
        })).collect::<Vec<_>>(),
        "hint": "pass one as `preset` in a render, or build a custom stack with `partials` or `wave`"
    })
}

fn render_action(ctx: &crate::tools::ToolContext, call: &Value) -> anyhow::Result<Value> {
    let path = ctx.resolve_path(call)?;
    let duration = synth::check_duration(call["duration"].as_f64().unwrap_or(1.0))?;
    let sample_rate = synth::check_sample_rate(
        call["sample_rate"]
            .as_u64()
            .unwrap_or(DEFAULT_SAMPLE_RATE as u64) as u32,
    )?;
    let peak = call["peak"]
        .as_f64()
        .unwrap_or(DEFAULT_PEAK)
        .clamp(0.0, 1.0);

    let (voice, preset) = build_voice(call, sample_rate)?;
    synth::require_sound(&voice)?;
    // A named preset brings its own shaping, because a bell that does not decay
    // is not a bell. An explicit `envelope`/`curve` still wins, so the caller
    // stays in charge.
    let envelope = match build_envelope(call)? {
        Some(envelope) => envelope,
        None => preset.map(|p| p.envelope()).unwrap_or_default(),
    };
    let curve = match call["curve"].as_str() {
        Some(name) => Curve::parse(name)?,
        None => preset.map(|p| p.curve()).unwrap_or_default(),
    };

    let mut samples = synth::render(&voice, duration, sample_rate, &envelope, curve);
    let gain = synth::normalize(&mut samples, peak);
    let bytes = wav::encode_wav(&samples, sample_rate)?;
    crate::tools::atomic_write(&path, &bytes)
        .with_context(|| format!("writing {}", path.display()))?;

    Ok(json!({
        "ok": true,
        "path": path.display().to_string(),
        "bytes": bytes.len(),
        "duration_secs": duration,
        "sample_rate": sample_rate,
        "channels": 1,
        "bits_per_sample": 16,
        "frames": samples.len(),
        "peak": peak,
        "rms": synth::rms(&samples),
        "normalization_gain": gain,
        "voice": synth::describe(&voice),
        "partials": voice.partial_count(),
        "preset": preset.map(|p| p.slug()),
        "envelope": envelope_summary(&envelope, curve),
        "hint": "verify with {\"tool\": \"sound\", \"action\": \"inspect\", \"file_path\": \"...\"}",
    }))
}

/// Sum several rendered WAVs into one track.
fn mix_action(ctx: &crate::tools::ToolContext, call: &Value) -> anyhow::Result<Value> {
    let path = ctx.resolve_path(call)?;
    let parsed = mix::parse_mix(ctx, call)?;
    let fade_in = call["fade_in"].as_f64().unwrap_or(DEFAULT_FADE_IN);
    let fade_out = call["fade_out"].as_f64().unwrap_or(DEFAULT_FADE_OUT);
    mix::check_secs(fade_in, "fade_in")?;
    mix::check_secs(fade_out, "fade_out")?;
    let peak = call["peak"]
        .as_f64()
        .unwrap_or(DEFAULT_PEAK)
        .clamp(0.0, 1.0);

    let (samples, gain) =
        mix::combine(&parsed.tracks, parsed.sample_rate, fade_in, fade_out, peak)?;
    let bytes = wav::encode_wav(&samples, parsed.sample_rate)?;
    crate::tools::atomic_write(&path, &bytes)
        .with_context(|| format!("writing {}", path.display()))?;

    Ok(json!({
        "ok": true,
        "path": path.display().to_string(),
        "bytes": bytes.len(),
        "duration_secs": samples.len() as f64 / parsed.sample_rate as f64,
        "sample_rate": parsed.sample_rate,
        "channels": 1,
        "bits_per_sample": 16,
        "frames": samples.len(),
        "peak": peak,
        "rms": synth::rms(&samples),
        "normalization_gain": gain,
        "layers": parsed.receipt,
        "fades": {"in": fade_in, "out": fade_out},
        "hint": "verify with {\"tool\": \"sound\", \"action\": \"inspect\", \"file_path\": \"...\"}",
    }))
}

/// Arrange rendered stems into a song on a tempo.
fn sequence_action(ctx: &crate::tools::ToolContext, call: &Value) -> anyhow::Result<Value> {
    let path = ctx.resolve_path(call)?;
    let arrangement = sequence::parse_arrangement(ctx, call)?;
    let samples = arrangement.render()?;
    let bytes = wav::encode_wav(&samples, arrangement.sample_rate)?;
    crate::tools::atomic_write(&path, &bytes)
        .with_context(|| format!("writing {}", path.display()))?;

    // Measured rather than requested: the glue pass moves the ceiling, so the
    // receipt reports what the file holds instead of what was asked for.
    let peak = samples
        .iter()
        .fold(0.0f64, |acc, value| acc.max(value.abs()));
    Ok(json!({
        "ok": true,
        "path": path.display().to_string(),
        "bytes": bytes.len(),
        "duration_secs": samples.len() as f64 / arrangement.sample_rate as f64,
        "sample_rate": arrangement.sample_rate,
        "channels": 1,
        "bits_per_sample": 16,
        "frames": samples.len(),
        "bpm": arrangement.bpm,
        "bars": arrangement.bars,
        "bar_secs": arrangement.bar_secs(),
        "chords": arrangement.chords.len(),
        "lead": arrangement.lead.reference_hz,
        "peak": peak,
        "rms": synth::rms(&samples),
        "sections": sequence::section_receipt(&arrangement.sections),
        "fades": {"in": arrangement.fade_in, "out": arrangement.fade_out},
        "hint": "verify with {\"tool\": \"sound\", \"action\": \"inspect\", \"file_path\": \"...\"}",
    }))
}

/// Read a WAV back and report what is actually in it.
fn inspect_action(ctx: &crate::tools::ToolContext, call: &Value) -> anyhow::Result<Value> {
    let path = ctx.resolve_path(call)?;
    let bytes = std::fs::read(&path)
        .with_context(|| format!("reading {} — create it with a render first", path.display()))?;
    let (samples, sample_rate) = wav::decode_wav(&bytes)?;
    let frames = samples.len();
    let peak = samples
        .iter()
        .fold(0.0f64, |acc, value| acc.max(value.abs()));
    let duration = frames as f64 / sample_rate as f64;

    // Zero crossings per second is a crude but honest pitch read: for a tone it
    // lands on the fundamental, and it catches a silent or detuned render.
    let crossings = samples
        .windows(2)
        .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
        .count();
    let estimated_hz = crossings as f64 / duration;

    Ok(json!({
        "ok": true,
        "path": path.display().to_string(),
        "bytes": bytes.len(),
        "format": "RIFF/WAVE PCM",
        "sample_rate": sample_rate,
        "channels": 1,
        "frames": frames,
        "duration_secs": duration,
        "peak": peak,
        "rms": synth::rms(&samples),
        "estimated_hz": if peak > 0.01 { estimated_hz } else { 0.0 },
        "silent": peak <= 0.001,
    }))
}

/// Ceiling on how many frames the receipt reports. A minute of audio at 44.1kHz
/// with a 512-sample frame is over 5000 frames; that is a picture for a screen, not
/// a number for a context window.
const MAX_REPORTED_FRAMES: usize = 120;

/// Decompose a WAV into a cochleagram: which frequencies, how loud, when.
///
/// This is `inspect` grown up. `inspect` reports one zero-crossing estimate for the
/// whole file, which is a guess that works on a pure tone and lies on everything
/// else. `analyze` runs the file through an auditory filter bank and says what is
/// really in there — per band, per frame — and where the pitch actually sits.
fn analyze_action(ctx: &crate::tools::ToolContext, call: &Value) -> anyhow::Result<Value> {
    let path = ctx.resolve_path(call)?;
    let bytes = std::fs::read(&path)
        .with_context(|| format!("reading {} — create it with a render first", path.display()))?;
    let (samples, sample_rate) = wav::decode_wav(&bytes)?;

    let bands = cochlea::check_bands(
        call.get("bands")
            .and_then(Value::as_u64)
            .unwrap_or(cochlea::DEFAULT_BANDS as u64) as usize,
    )?;
    let frame = call
        .get("frame")
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(cochlea::DEFAULT_FRAME);
    cochlea::check_frame(frame)?;

    let cochlea = cochlea::Cochlea::new(bands, sample_rate, frame)?;
    let gram = cochlea.analyze(&samples);

    // Report every frame when the picture is small, otherwise sample evenly across
    // it so the shape of the file survives without the whole matrix.
    let total = gram.frame_count();
    let stride = total.div_ceil(MAX_REPORTED_FRAMES).max(1);
    // The tonotopic trace comes from the cochleagram itself, so the receipt and the
    // unit tests read the same numbers.
    let track = gram.pitch_track();
    let pitch_track: Vec<Value> = track
        .iter()
        .enumerate()
        .filter(|(index, _)| index % stride == 0)
        .map(|(index, band)| match band {
            Some(band) => json!({
                "frame": index,
                "hz": (gram.centers[*band] * 10.0).round() / 10.0
            }),
            None => json!({"frame": index, "hz": null}),
        })
        .collect();

    let center_frequencies: Vec<u32> = gram
        .centers
        .iter()
        .map(|center| center.round() as u32)
        .collect();

    Ok(json!({
        "ok": true,
        "path": path.display().to_string(),
        "cochlea": cochlea.describe(),
        "cochleagram": gram.describe(),
        "bands": gram.band_count(),
        "band_hz": center_frequencies,
        "frames": total,
        "frame_stride": stride,
        "pitch_track": pitch_track,
        "peak_energy_db": gram.peak_energy_db(),
        "silent": gram.peak_energy_db() <= cochlea::FLOOR_DB,
        "note": "peak_hz is the loudest auditory band per frame — a pitch estimate, not a frequency measurement. A complex tone peaks at its fundamental even when that fundamental is absent from the spectrum.",
    }))
}

/// Build the voice from whichever source the caller supplied, in the order
/// `preset` → `partials` → `wave`. Sources combine: a preset can be darkened
/// with noise, and a wave can gain a noise layer.
pub(crate) fn build_voice(
    call: &Value,
    sample_rate: u32,
) -> anyhow::Result<(Voice, Option<Preset>)> {
    let fundamental =
        synth::check_freq(call["fundamental"].as_f64().unwrap_or(DEFAULT_FUNDAMENTAL))?;

    let mut preset = None;
    let mut voice = if let Some(name) = call["preset"].as_str() {
        let parsed = Preset::parse(name)?;
        preset = Some(parsed);
        parsed.voice(fundamental)
    } else if let Some(partials) = call["partials"].as_array() {
        synth::check_partial_count(partials.len())?;
        Voice {
            partials: parse_partials(partials)?,
            noise: None,
        }
    } else if let Some(name) = call["wave"].as_str() {
        let waveform = Waveform::parse(name)?;
        let nyquist = sample_rate as f64 / 2.0;
        let mut partials = waveform.partials(fundamental, nyquist);
        // The caller's cap wins over the band limit: 4 harmonics of a saw is a
        // warmer, rounder tone than the full series.
        if let Some(cap) = call["harmonics"].as_u64() {
            anyhow::ensure!(
                cap <= MAX_HARMONICS as u64,
                "harmonics {cap} is too many — the ceiling is {MAX_HARMONICS}"
            );
            partials.truncate(cap as usize);
        }
        anyhow::ensure!(
            !partials.is_empty(),
            "wave '{name}' at {fundamental}Hz produced no partials — pass a lower fundamental or a higher sample_rate"
        );
        Voice {
            partials,
            noise: None,
        }
    } else {
        Voice::default()
    };

    if let Some(noise) = parse_noise(call)? {
        // Merging rather than replacing: a preset plus noise is a richer sound,
        // and silently dropping one of them would be a surprise.
        voice.noise = Some(noise);
    }
    Ok((voice, preset))
}

/// Parse the explicit partial stack, with a remedy naming the missing field.
fn parse_partials(partials: &[Value]) -> anyhow::Result<Vec<Partial>> {
    let mut out = Vec::with_capacity(partials.len());
    for (index, entry) in partials.iter().enumerate() {
        let freq = entry["freq"].as_f64().with_context(|| {
            format!("partials[{index}] is missing a numeric 'freq' (the frequency in Hz)")
        })?;
        synth::check_freq(freq).with_context(|| format!("partials[{index}] has freq {freq}"))?;
        let amp = entry["amp"].as_f64().unwrap_or(1.0);
        anyhow::ensure!(
            amp.is_finite() && amp.abs() <= 100.0,
            "partials[{index}] has an unusable amplitude {amp} — pass a finite number in -100..100"
        );
        let glide_to = match &entry["glide_to"] {
            Value::Null => None,
            other => Some(synth::check_freq(other.as_f64().with_context(|| {
                format!("partials[{index}].glide_to must be a number of Hz")
            })?)?),
        };
        let phase = entry["phase"].as_f64().unwrap_or(0.0);
        anyhow::ensure!(
            phase.is_finite(),
            "partials[{index}] has a non-finite phase {phase}"
        );
        out.push(Partial {
            freq,
            amp,
            phase,
            glide_to,
        });
    }
    Ok(out)
}

/// Parse the noise layer: an object, or a bare amount.
fn parse_noise(call: &Value) -> anyhow::Result<Option<NoiseSpec>> {
    match &call["noise"] {
        Value::Null => Ok(None),
        Value::Number(number) => {
            let amount = number.as_f64().context("noise must be a number")?;
            Ok(Some(NoiseSpec {
                amount: check_amount(amount)?,
                lowpass: 1.0,
                seed: 1,
            }))
        }
        object => {
            let amount = object["amount"].as_f64().unwrap_or(1.0);
            Ok(Some(NoiseSpec {
                amount: check_amount(amount)?,
                lowpass: object["lowpass"].as_f64().unwrap_or(1.0).clamp(0.02, 1.0),
                seed: object["seed"].as_u64().unwrap_or(1),
            }))
        }
    }
}

fn check_amount(amount: f64) -> anyhow::Result<f64> {
    anyhow::ensure!(
        amount.is_finite() && (0.0..=10.0).contains(&amount),
        "noise amount {amount} is out of range — pass a number in 0..10 (0 means no noise)"
    );
    Ok(amount)
}

/// Parse the ADSR envelope, rejecting negative legs by name.
///
/// `None` when the caller passed no envelope, so the render can fall back to the
/// preset's own shaping instead of a flat one.
fn build_envelope(call: &Value) -> anyhow::Result<Option<Envelope>> {
    let default = Envelope::default();
    let object = &call["envelope"];
    if object.is_null() {
        return Ok(None);
    }
    let read = |key: &str, fallback: f64| -> anyhow::Result<f64> {
        let value = object[key].as_f64().unwrap_or(fallback);
        anyhow::ensure!(
            value.is_finite() && value >= 0.0,
            "envelope.{key} is {value} — pass a non-negative number of seconds"
        );
        Ok(value)
    };
    let envelope = Envelope {
        attack: read("attack", default.attack)?,
        decay: read("decay", default.decay)?,
        sustain: object["sustain"]
            .as_f64()
            .unwrap_or(default.sustain)
            .clamp(0.0, 1.0),
        release: read("release", default.release)?,
    };
    Ok(Some(envelope))
}

/// Envelope summary for the receipt, so the caller can see the shape it asked for.
fn envelope_summary(envelope: &Envelope, curve: Curve) -> Value {
    json!({
        "attack": envelope.attack,
        "decay": envelope.decay,
        "sustain": envelope.sustain,
        "release": envelope.release,
        "curve": match curve {
            Curve::Linear => "linear",
            Curve::Exponential => "exp",
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Render into the throwaway context's workdir, so path confinement is
    /// exercised on every tool-level test rather than assumed.
    fn workdir(ctx: &crate::tools::ToolContext) -> &std::path::Path {
        &ctx.config.workdir
    }

    #[tokio::test]
    async fn a_preset_renders_a_playable_wav() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "bell.wav",
                "preset": "bell",
                "duration": 0.5,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["sample_rate"], 8000);
        assert_eq!(result["bits_per_sample"], 16);
        assert_eq!(result["channels"], 1);
        // 0.5s at 8kHz is 4000 frames.
        assert_eq!(result["frames"], 4000);
        assert!(result["bytes"].as_u64().unwrap() >= 44);
        assert!(
            result["rms"].as_f64().unwrap() > 0.0,
            "the file is not silent"
        );
        assert!(workdir(&ctx).join("bell.wav").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    /// Acceptance: the render can be verified, and the verified numbers match
    /// what was asked for.
    #[tokio::test]
    async fn a_render_round_trips_through_inspect() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "tone.wav",
                "partials": [{"freq": 440.0, "amp": 1.0}],
                "duration": 1.0,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        let report = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "inspect", "file_path": "tone.wav"}),
        )
        .await
        .unwrap();
        assert_eq!(report["sample_rate"], 8000);
        assert_eq!(report["frames"], 8000);
        assert!((report["duration_secs"].as_f64().unwrap() - 1.0).abs() < 1e-6);
        assert_eq!(report["silent"], false);
        // 440Hz over 1s is 440 zero crossings: the honest pitch check.
        let hz = report["estimated_hz"].as_f64().unwrap();
        assert!((hz - 440.0).abs() < 5.0, "estimated {hz}Hz");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A square wave is its harmonic series — asserted through the tool, not
    /// just the synth.
    #[tokio::test]
    async fn a_wave_expands_into_its_harmonic_series() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "square.wav",
                "wave": "square",
                "fundamental": 220.0,
                "duration": 0.2,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        // 220Hz square at 8kHz: odd harmonics under the 0.9 Nyquist guard
        // (3600Hz) are 220, 660, 1100, 1540, 1980, 2420, 2860, 3300 = 8.
        assert_eq!(result["partials"], 8);
        assert!(result["voice"].as_str().unwrap().contains("220.0Hz"));
        // The square's second partial is the 3rd harmonic, not the 2nd.
        assert!(result["voice"].as_str().unwrap().contains("660.0Hz"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// The harmonics cap must actually cap.
    #[tokio::test]
    async fn the_harmonics_cap_limits_the_stack() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "capped.wav",
                "wave": "saw",
                "fundamental": 220.0,
                "harmonics": 3,
                "duration": 0.1,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["partials"], 3);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Colliding partials are the whole point: two sines must survive the mix.
    #[tokio::test]
    async fn two_colliding_partials_render_a_sum() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "fifth.wav",
                "partials": [
                    {"freq": 330.0, "amp": 0.5},
                    {"freq": 495.0, "amp": 0.5}
                ],
                "duration": 0.2,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["partials"], 2);
        assert!(result["rms"].as_f64().unwrap() > 0.1);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A glide has to be honoured, and reported.
    #[tokio::test]
    async fn a_glide_partial_is_accepted_and_reported() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "glide.wav",
                "partials": [{"freq": 100.0, "amp": 1.0, "glide_to": 800.0}],
                "duration": 0.5,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        assert!(result["voice"].as_str().unwrap().contains("100.0->800.0Hz"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// Noise is a layer, not a replacement: preset + noise keeps both.
    #[tokio::test]
    async fn noise_merges_with_a_preset() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "noisy.wav",
                "preset": "rain",
                "noise": {"amount": 0.5, "lowpass": 0.3, "seed": 9},
                "duration": 0.2,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        assert!(result["voice"].as_str().unwrap().contains("noise"));
        // A bare number works too.
        let bare = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "bare.wav",
                "wave": "sine",
                "noise": 0.2,
                "duration": 0.2,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        assert!(bare["voice"].as_str().unwrap().contains("noise"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// The exponential curve is the difference between a bell and a fader.
    #[tokio::test]
    async fn an_exponential_curve_changes_the_envelope() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let mut base = json!({
            "tool": "sound",
            "action": "render",
            "file_path": "lin.wav",
            "wave": "sine",
            "duration": 0.5,
            "sample_rate": 8000,
            "envelope": {"attack": 0.0, "decay": 0.1, "sustain": 1.0, "release": 0.4}
        });
        crate::tools::dispatch(&mut ctx, &base).await.unwrap();
        base["file_path"] = json!("exp.wav");
        base["curve"] = json!("exp");
        let result = crate::tools::dispatch(&mut ctx, &base).await.unwrap();
        assert_eq!(result["envelope"]["curve"], "exp");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Determinism: the same arguments must produce the same file bytes.
    #[tokio::test]
    async fn the_same_arguments_render_the_same_bytes() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let call = json!({
            "tool": "sound",
            "action": "render",
            "file_path": "first.wav",
            "wave": "saw",
            "fundamental": 110.0,
            "noise": {"amount": 0.3, "seed": 5},
            "duration": 0.3,
            "sample_rate": 8000,
        });
        crate::tools::dispatch(&mut ctx, &call).await.unwrap();
        let mut second = call.clone();
        second["file_path"] = json!("second.wav");
        crate::tools::dispatch(&mut ctx, &second).await.unwrap();
        let a = std::fs::read(workdir(&ctx).join("first.wav")).unwrap();
        let b = std::fs::read(workdir(&ctx).join("second.wav")).unwrap();
        assert_eq!(a, b, "identical arguments must give identical bytes");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A different seed must give a different file, or noise is decorative.
    #[tokio::test]
    async fn a_different_seed_changes_the_noise() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let base = json!({
            "tool": "sound",
            "action": "render",
            "file_path": "a.wav",
            "wave": "sine",
            "duration": 0.2,
            "sample_rate": 8000,
            "noise": {"amount": 1.0, "seed": 1}
        });
        crate::tools::dispatch(&mut ctx, &base).await.unwrap();
        let mut other = base.clone();
        other["file_path"] = json!("b.wav");
        other["noise"]["seed"] = json!(2);
        crate::tools::dispatch(&mut ctx, &other).await.unwrap();
        let a = std::fs::read(workdir(&ctx).join("a.wav")).unwrap();
        let b = std::fs::read(workdir(&ctx).join("b.wav")).unwrap();
        assert_ne!(a, b);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_presets_action_lists_every_preset() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result =
            crate::tools::dispatch(&mut ctx, &json!({"tool": "sound", "action": "presets"}))
                .await
                .unwrap();
        let presets = result["presets"].as_array().unwrap();
        assert_eq!(presets.len(), PRESETS.len());
        assert!(
            presets
                .iter()
                .all(|p| p["description"].as_str().unwrap().len() > 5)
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_bare_call_lists_presets_rather_than_writing_a_file() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(&mut ctx, &json!({"tool": "sound"}))
            .await
            .unwrap();
        assert_eq!(result["ok"], true);
        assert!(result["presets"].as_array().is_some());
        assert!(
            std::fs::read_dir(workdir(&ctx)).unwrap().next().is_none(),
            "a read must not create files"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Every named preset has to render, or the schema is lying.
    #[tokio::test]
    async fn every_preset_renders() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        for preset in PRESETS {
            let result = crate::tools::dispatch(
                &mut ctx,
                &json!({
                    "tool": "sound",
                    "action": "render",
                    "file_path": format!("{}.wav", preset.slug()),
                    "preset": preset.slug(),
                    "duration": 0.05,
                    "sample_rate": 8000,
                }),
            )
            .await
            .unwrap_or_else(|error| panic!("{} failed: {error}", preset.slug()));
            assert!(
                result["rms"].as_f64().unwrap() > 0.0,
                "{} rendered silence",
                preset.slug()
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_unknown_preset_lists_the_valid_ones() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "x.wav",
                "preset": "kazoo"
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("bell"), "{err}");
        assert!(err.contains("rain"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_unknown_action_lists_the_valid_ones() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(&mut ctx, &json!({"tool": "sound", "action": "explode"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("render"), "{err}");
        assert!(err.contains("inspect"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A render with no source would write silence and leave the caller
    /// guessing, so it fails with a remedy instead.
    #[tokio::test]
    async fn a_render_without_a_source_is_refused_with_a_remedy() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "render", "file_path": "empty.wav"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("preset"), "{err}");
        assert!(
            !workdir(&ctx).join("empty.wav").exists(),
            "nothing was written"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_missing_file_path_is_refused() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "render", "preset": "beep"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("file_path"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Output must stay inside the workdir like every other file tool.
    #[tokio::test]
    async fn a_render_cannot_escape_the_workdir() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "../evil.wav",
                "preset": "beep"
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("outside the working directory"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_out_of_range_duration_is_refused_with_its_bounds() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "x.wav",
                "preset": "beep",
                "duration": 0.0
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("0.005"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_out_of_range_sample_rate_is_refused_with_a_remedy() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "x.wav",
                "preset": "beep",
                "sample_rate": 500
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("44100"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_partial_without_a_frequency_is_refused_by_index() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "x.wav",
                "partials": [{"freq": 440.0, "amp": 1.0}, {"amp": 1.0}]
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("partials[1]"), "{err}");
        assert!(err.contains("freq"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_negative_envelope_leg_is_refused_by_name() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "x.wav",
                "preset": "beep",
                "envelope": {"attack": -1.0}
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("envelope.attack"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_out_of_range_noise_amount_is_refused() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "x.wav",
                "wave": "sine",
                "noise": 500.0
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("noise amount"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn inspecting_a_missing_file_names_the_remedy() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "inspect", "file_path": "nope.wav"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("render"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Inspecting a non-audio file must say what it expected, not crash.
    #[tokio::test]
    async fn inspecting_a_non_audio_file_is_refused_clearly() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        std::fs::write(workdir(&ctx).join("notes.txt"), "hello").unwrap();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "inspect", "file_path": "notes.txt"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("RIFF"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A silent render must be reported as silent, not passed off as success.
    #[tokio::test]
    async fn a_silent_render_is_flagged_by_inspect() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "quiet.wav",
                "wave": "sine",
                "peak": 0.0,
                "duration": 0.1,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        let report = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "inspect", "file_path": "quiet.wav"}),
        )
        .await
        .unwrap();
        assert_eq!(report["silent"], true);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Render a stem for the sequence tests: one tone, normalized like a real one.
    async fn render_stem(
        ctx: &mut crate::tools::ToolContext,
        path: &str,
        freq: f64,
        duration: f64,
    ) {
        crate::tools::dispatch(
            ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": path,
                "partials": [{"freq": freq, "amp": 1.0}],
                "duration": duration,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
    }

    /// The stems a `sequence` call needs, rendered into the test workdir.
    async fn render_track_stems(ctx: &mut crate::tools::ToolContext) {
        render_stem(ctx, "pad.wav", 220.0, 0.5).await;
        render_stem(ctx, "bass.wav", 55.0, 0.5).await;
        render_stem(ctx, "kick.wav", 60.0, 0.1).await;
        render_stem(ctx, "lead.wav", 440.0, 0.2).await;
    }

    /// A `sequence` call with the reference arrangement's shape: four bars of
    /// pad, bass, drums and arp.
    fn sequence_call(path: &str) -> Value {
        json!({
            "tool": "sound",
            "action": "sequence",
            "file_path": path,
            "bpm": 100,
            "bars": 4,
            "chords": [{"pad": "pad.wav", "bass": "bass.wav", "arp": [440.0, 523.25]}],
            "kit": {"kick": "kick.wav"},
            "lead": {"path": "lead.wav", "reference_hz": 440.0},
            "sections": [{"bars": 4, "pad_gain": 0.3, "bass": true, "drums": true, "arp_steps": 8, "arp_gain": 0.2}],
            "fade_in": 0.0,
            "fade_out": 0.0
        })
    }

    /// Acceptance: the action exists, arranges its stems, and writes a file whose
    /// length comes from the tempo rather than from the caller.
    #[tokio::test]
    async fn a_sequence_arranges_its_stems_into_a_track() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_track_stems(&mut ctx).await;
        let result = crate::tools::dispatch(&mut ctx, &sequence_call("song.wav"))
            .await
            .unwrap();
        assert_eq!(result["ok"], true);
        assert!((result["bpm"].as_f64().unwrap() - 100.0).abs() < 1e-9);
        assert_eq!(result["bars"], 4);
        // Four bars of 4/4 at 100 BPM is 9.6s, and 8kHz makes 76800 frames.
        assert_eq!(result["frames"], 76800);
        assert!(
            result["rms"].as_f64().unwrap() > 0.0,
            "the track is not silent"
        );
        assert!(workdir(&ctx).join("song.wav").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    /// The receipt has to name the arrangement, or the caller cannot tell what it
    /// got: tempo, bars, chords, and what each section covered.
    #[tokio::test]
    async fn the_sequence_receipt_reports_the_arrangement() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_track_stems(&mut ctx).await;
        let result = crate::tools::dispatch(&mut ctx, &sequence_call("song.wav"))
            .await
            .unwrap();
        assert_eq!(result["chords"], 1);
        assert!((result["bar_secs"].as_f64().unwrap() - 2.4).abs() < 1e-9);
        let sections = result["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0]["bars"], 4);
        assert_eq!(sections[0]["start_bar"], 0);
        assert_eq!(sections[0]["drums"], true);
        std::fs::remove_dir_all(dir).ok();
    }

    /// The sections must tile the length exactly, or bars are silently dropped.
    #[tokio::test]
    async fn sections_that_miss_bars_are_refused_with_both_numbers() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_track_stems(&mut ctx).await;
        let mut call = sequence_call("song.wav");
        call["bars"] = json!(8);
        let err = crate::tools::dispatch(&mut ctx, &call)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("4"), "{err}");
        assert!(err.contains("8"), "{err}");
        assert!(
            !workdir(&ctx).join("song.wav").exists(),
            "nothing was written"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A sequence with no chords names the field it wanted.
    #[tokio::test]
    async fn a_sequence_without_chords_is_refused_with_a_remedy() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_track_stems(&mut ctx).await;
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "sequence", "file_path": "song.wav"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("chords"), "{err}");
        assert!(
            !workdir(&ctx).join("song.wav").exists(),
            "nothing was written"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Every stem must land on one rate, or the whole track is quietly detuned.
    #[tokio::test]
    async fn a_sequence_stem_at_another_rate_is_refused() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_track_stems(&mut ctx).await;
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "other.wav",
                "partials": [{"freq": 440.0, "amp": 1.0}],
                "duration": 0.1,
                "sample_rate": 16000
            }),
        )
        .await
        .unwrap();
        let mut call = sequence_call("song.wav");
        call["chords"][0]["pad"] = json!("other.wav");
        let err = crate::tools::dispatch(&mut ctx, &call)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("chords[0]"), "{err}");
        assert!(err.contains("Hz"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Determinism carries through the arrangement: the same stems and sections
    /// must give the same bytes.
    #[tokio::test]
    async fn the_same_sequence_renders_the_same_bytes() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_track_stems(&mut ctx).await;
        crate::tools::dispatch(&mut ctx, &sequence_call("first.wav"))
            .await
            .unwrap();
        crate::tools::dispatch(&mut ctx, &sequence_call("second.wav"))
            .await
            .unwrap();
        let a = std::fs::read(workdir(&ctx).join("first.wav")).unwrap();
        let b = std::fs::read(workdir(&ctx).join("second.wav")).unwrap();
        assert_eq!(a, b, "identical arrangements must give identical bytes");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The reference arrangement, rendered from the real stems: a 25-bar, 60-second
    /// cyberpunk track at 100 BPM. Ignored by default because it reads the
    /// repository's stems and writes into `target/demo-sounds`.
    #[tokio::test]
    #[ignore = "reads the repo's stems and writes target/demo-sounds for listening"]
    async fn renders_the_reference_track_from_the_repo_stems() {
        let out_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("demo-sounds");
        std::fs::create_dir_all(&out_dir).unwrap();
        let (mut ctx, dir) = crate::tools::test_tool_context();

        // The progression is Am - F - C - G, each chord a pad, a sub and its own
        // arp notes an octave above the pad root.
        let chords = [
            ("pad_am", "bass_a", vec![440.0, 523.25, 659.25, 880.0]),
            ("pad_f", "bass_f", vec![349.23, 440.0, 523.25, 698.46]),
            ("pad_c", "bass_c", vec![523.25, 659.25, 783.99, 1046.5]),
            ("pad_g", "bass_g", vec![392.0, 493.88, 587.33, 783.99]),
        ];
        for (pad, bass, _arp) in &chords {
            for stem in [pad, bass] {
                let bytes = std::fs::read(format!("{stem}.wav"))
                    .unwrap_or_else(|error| panic!("{stem}.wav missing: {error}"));
                std::fs::write(dir.join(format!("{stem}.wav")), bytes).unwrap();
            }
        }
        for stem in [
            "lead_pluck",
            "drum_kick",
            "drum_snare",
            "drum_hat",
            "drum_ohat",
        ] {
            let bytes = std::fs::read(format!("{stem}.wav"))
                .unwrap_or_else(|error| panic!("{stem}.wav missing: {error}"));
            std::fs::write(dir.join(format!("{stem}.wav")), bytes).unwrap();
        }

        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "sequence",
                "file_path": "cyberpunk_track.wav",
                "bpm": 100,
                "bars": 25,
                "chords": chords.iter().map(|(pad, bass, arp)| json!({
                    "pad": format!("{pad}.wav"),
                    "bass": format!("{bass}.wav"),
                    "arp": arp,
                })).collect::<Vec<_>>(),
                "kit": {
                    "kick": "drum_kick.wav",
                    "snare": "drum_snare.wav",
                    "hat": "drum_hat.wav",
                    "open_hat": "drum_ohat.wav"
                },
                "lead": {"path": "lead_pluck.wav", "reference_hz": 440.0}
            }),
        )
        .await
        .unwrap();

        // The arrangement is a full minute, and the reference sections tile it.
        assert!((result["duration_secs"].as_f64().unwrap() - 60.0).abs() < 1e-6);
        assert_eq!(result["sections"].as_array().unwrap().len(), 6);
        assert!(
            result["rms"].as_f64().unwrap() > 0.05,
            "the track is too quiet"
        );

        std::fs::copy(
            dir.join("cyberpunk_track.wav"),
            out_dir.join("cyberpunk_track.wav"),
        )
        .unwrap();
        println!("reference track written to {}", out_dir.display());
        std::fs::remove_dir_all(dir).ok();
    }

    /// Render a few sounds into `target/demo-sounds/` for external checking
    /// (an FFT of the output is the only honest way to verify the synthesis).
    /// Ignored by default so `cargo test` stays fast and side-effect free.
    #[tokio::test]
    #[ignore = "writes demo files into target/demo-sounds for manual listening"]
    async fn renders_demo_sounds_for_listening() {
        let out_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("demo-sounds");
        std::fs::create_dir_all(&out_dir).unwrap();
        let (mut ctx, dir) = crate::tools::test_tool_context();
        // The demo renders through the real tool, into the real workdir, and the
        // files are then copied out so they survive the temp-dir cleanup.
        let demos = [
            json!({"file_path": "square_220.wav", "wave": "square", "fundamental": 220.0, "duration": 1.0}),
            json!({"file_path": "saw_220.wav", "wave": "saw", "fundamental": 220.0, "duration": 1.0}),
            json!({"file_path": "triangle_220.wav", "wave": "triangle", "fundamental": 220.0, "duration": 1.0}),
            // Presets render without an explicit envelope so their own shaping
            // shows through — overriding it here would flatten a bell into a drone.
            json!({"file_path": "bell.wav", "preset": "bell", "duration": 1.0}),
            json!({"file_path": "chime.wav", "preset": "chime", "duration": 1.0}),
            json!({"file_path": "pluck.wav", "preset": "pluck", "duration": 1.0}),
            json!({"file_path": "thump.wav", "preset": "thump", "duration": 1.0}),
            json!({"file_path": "organ.wav", "preset": "organ", "duration": 1.0}),
            json!({"file_path": "sweep.wav", "preset": "sweep", "duration": 1.0}),
            json!({"file_path": "laser.wav", "preset": "laser", "duration": 1.0}),
            json!({"file_path": "whoosh.wav", "preset": "whoosh", "duration": 1.0}),
            json!({"file_path": "rain.wav", "preset": "rain", "duration": 1.0}),
            // A custom stack: a fifth plus a detuned partial beating against it.
            json!({
                "file_path": "beating.wav",
                "partials": [
                    {"freq": 440.0, "amp": 0.5},
                    {"freq": 443.0, "amp": 0.5}
                ],
                "duration": 1.0
            }),
        ];
        for demo in demos {
            let mut call = json!({
                "tool": "sound",
                "action": "render",
                "sample_rate": 44100
            });
            for (key, value) in demo.as_object().unwrap() {
                call[key] = value.clone();
            }
            crate::tools::dispatch(&mut ctx, &call)
                .await
                .unwrap_or_else(|error| panic!("{}: {error}", demo["file_path"]));
        }
        // A real mix: the demo renders are the layers. Two tones at different
        // gains, one of them pulsing, so the output has something to hear.
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "mix_demo.wav",
                "layers": [
                    {"path": "square_220.wav", "gain": 1.0},
                    {"path": "bell.wav", "gain": 0.7, "pulse": {"rate": 0.5, "depth": 0.3}},
                    {"path": "sweep.wav", "gain": 0.4, "offset": 0.5}
                ],
                "fade_in": 0.2,
                "fade_out": 1.0
            }),
        )
        .await
        .unwrap();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "wav") {
                std::fs::copy(&path, out_dir.join(path.file_name().unwrap())).unwrap();
            }
        }
        println!("demo sounds written to {}", out_dir.display());
        std::fs::remove_dir_all(dir).ok();
    }

    /// Acceptance: the bell preset must actually decay, measured on the rendered
    /// samples rather than on the envelope. This is the bug the FFT caught: a
    /// bell rendered flat is a drone, and no unit test of the envelope would
    /// have noticed.
    #[tokio::test]
    async fn the_bell_preset_decays_in_the_rendered_audio() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "bell.wav",
                "preset": "bell",
                "duration": 1.0,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        let (samples, rate) =
            wav::decode_wav(&std::fs::read(workdir(&ctx).join("bell.wav")).unwrap()).unwrap();
        let window = |from: usize, to: usize| {
            let slice = &samples[from..to];
            (slice.iter().map(|s| s * s).sum::<f64>() / slice.len() as f64).sqrt()
        };
        let start = window(0, rate as usize / 10);
        let middle = window(rate as usize / 2, rate as usize / 2 + rate as usize / 10);
        let end = window(samples.len() - rate as usize / 10, samples.len());
        assert!(start > 0.01, "the bell never sounds: {start:.4}");
        assert!(
            end < start * 0.2,
            "the bell must decay: start {start:.4} end {end:.4}"
        );
        assert!(middle > end * 2.0, "the tail must be quieter than the body");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A sustained preset must not be shaped like a struck one.
    #[tokio::test]
    async fn a_sustained_preset_holds_its_level() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "organ.wav",
                "preset": "organ",
                "duration": 1.0,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        let (samples, rate) =
            wav::decode_wav(&std::fs::read(workdir(&ctx).join("organ.wav")).unwrap()).unwrap();
        let window = |from: usize, to: usize| {
            let slice = &samples[from..to];
            (slice.iter().map(|s| s * s).sum::<f64>() / slice.len() as f64).sqrt()
        };
        let early = window(rate as usize / 4, rate as usize / 4 + rate as usize / 10);
        let late = window(
            3 * rate as usize / 4,
            3 * rate as usize / 4 + rate as usize / 10,
        );
        assert!(
            late > early * 0.7,
            "an organ must hold: early {early:.4} late {late:.4}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// An explicit envelope must override the preset's shaping — the caller
    /// stays in charge even when the preset has an opinion.
    #[tokio::test]
    async fn an_explicit_envelope_overrides_the_preset() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "bell_flat.wav",
                "preset": "bell",
                "duration": 1.0,
                "sample_rate": 8000,
                "envelope": {"attack": 0.0, "decay": 0.0, "sustain": 1.0, "release": 0.0}
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["envelope"]["decay"], 0.0);
        let (samples, rate) =
            wav::decode_wav(&std::fs::read(workdir(&ctx).join("bell_flat.wav")).unwrap()).unwrap();
        let window = |from: usize, to: usize| {
            let slice = &samples[from..to];
            (slice.iter().map(|s| s * s).sum::<f64>() / slice.len() as f64).sqrt()
        };
        let peak = samples.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
        let early = window(rate as usize / 4, rate as usize / 4 + rate as usize / 10);
        let late = window(
            3 * rate as usize / 4,
            3 * rate as usize / 4 + rate as usize / 10,
        );
        // A bell is peaky (crest factor ~2.4), so its RMS sits below the peak —
        // what matters is that a flat envelope holds the same level throughout.
        assert!(peak > 0.8, "the render is too quiet: {peak:.4}");
        assert!(
            late > early * 0.9,
            "a flat envelope must hold its level: early {early:.4} late {late:.4}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// The receipt has to name the preset, or the caller cannot tell what it got.
    #[tokio::test]
    async fn the_receipt_names_the_preset_and_its_shaping() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "chime.wav",
                "preset": "chime",
                "duration": 0.2,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["preset"], "chime");
        assert_eq!(result["envelope"]["curve"], "exp");
        // No preset means no preset in the receipt.
        let plain = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "plain.wav",
                "wave": "sine",
                "duration": 0.1,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        assert!(plain["preset"].is_null(), "{}", plain["preset"]);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Render a layer and return its path, so mix tests build real files rather
    /// than mocking the decoder.
    async fn render_layer(
        ctx: &mut crate::tools::ToolContext,
        path: &str,
        freq: f64,
        amp: f64,
        duration: f64,
    ) {
        crate::tools::dispatch(
            ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": path,
                "partials": [{"freq": freq, "amp": amp}],
                "duration": duration,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
    }

    /// Acceptance: the mix action exists, sums its layers, and writes a file.
    #[tokio::test]
    async fn a_mix_sums_its_layers_into_one_track() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_layer(&mut ctx, "bed.wav", 100.0, 1.0, 0.2).await;
        render_layer(&mut ctx, "lead.wav", 400.0, 0.5, 0.2).await;
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "track.wav",
                "layers": [
                    {"path": "bed.wav", "gain": 1.0},
                    {"path": "lead.wav", "gain": 0.6}
                ],
                "fade_in": 0.0,
                "fade_out": 0.0,
                "sample_rate": 8000
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["layers"].as_array().unwrap().len(), 2);
        // 0.2s at 8kHz, both layers the same length.
        assert_eq!(result["frames"], 1600);
        assert!(
            result["rms"].as_f64().unwrap() > 0.0,
            "the mix is not silent"
        );
        assert!(workdir(&ctx).join("track.wav").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    /// A muted layer must contribute nothing: `gain: 0` is a fader, not a bug.
    #[tokio::test]
    async fn a_zero_gain_layer_is_muted() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_layer(&mut ctx, "loud.wav", 100.0, 1.0, 0.1).await;
        render_layer(&mut ctx, "quiet.wav", 100.0, 1.0, 0.1).await;
        let muted = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "muted.wav",
                "layers": [{"path": "loud.wav", "gain": 1.0}, {"path": "quiet.wav", "gain": 0.0}],
                "fade_in": 0.0,
                "fade_out": 0.0
            }),
        )
        .await
        .unwrap();
        let solo = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "solo.wav",
                "layers": [{"path": "loud.wav", "gain": 1.0}],
                "fade_in": 0.0,
                "fade_out": 0.0
            }),
        )
        .await
        .unwrap();
        // Both renders are the same tone normalized to the same peak, so muting
        // the second layer must reproduce the first exactly.
        let a = std::fs::read(workdir(&ctx).join("muted.wav")).unwrap();
        let b = std::fs::read(workdir(&ctx).join("solo.wav")).unwrap();
        assert_eq!(a, b, "a muted layer must add nothing");
        assert!(muted["rms"].as_f64().unwrap() > 0.0);
        assert_eq!(solo["rms"], muted["rms"]);
        std::fs::remove_dir_all(dir).ok();
    }

    /// An offset stretches the mix: the timeline has to grow past the lead-in.
    #[tokio::test]
    async fn an_offset_stretches_the_timeline() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_layer(&mut ctx, "tone.wav", 220.0, 1.0, 0.1).await;
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "delayed.wav",
                "layers": [{"path": "tone.wav", "offset": 0.1}],
                "fade_in": 0.0,
                "fade_out": 0.0
            }),
        )
        .await
        .unwrap();
        // 0.1s of silence plus 0.1s of tone.
        assert_eq!(result["frames"], 1600);
        let (samples, _) =
            wav::decode_wav(&std::fs::read(workdir(&ctx).join("delayed.wav")).unwrap()).unwrap();
        assert!(
            samples[..800].iter().all(|s| s.abs() < 1e-6),
            "the lead-in must be silent"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Layers from different renders must agree on a sample rate, or the mix is
    /// quietly detuned. Refused by name instead.
    #[tokio::test]
    async fn mismatched_sample_rates_are_refused() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_layer(&mut ctx, "a.wav", 220.0, 1.0, 0.1).await;
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "b.wav",
                "partials": [{"freq": 440.0, "amp": 1.0}],
                "duration": 0.1,
                "sample_rate": 16000
            }),
        )
        .await
        .unwrap();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "bad.wav",
                "layers": [{"path": "a.wav"}, {"path": "b.wav"}]
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("layers[1]"), "{err}");
        assert!(err.contains("Hz"), "{err}");
        assert!(
            !workdir(&ctx).join("bad.wav").exists(),
            "nothing was written"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A mix with no layers is a mistake, and the remedy has to say what to do.
    #[tokio::test]
    async fn a_mix_without_layers_is_refused_with_a_remedy() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "mix", "file_path": "empty.wav"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("layers"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A layer that does not exist must name itself, not just fail.
    #[tokio::test]
    async fn a_missing_layer_names_its_index_and_path() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "x.wav",
                "layers": [{"path": "nope.wav"}]
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("layers[0]"), "{err}");
        assert!(err.contains("nope.wav"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A mix cannot escape the working directory either, even one layer deep.
    #[tokio::test]
    async fn a_mix_layer_cannot_escape_the_workdir() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "ok.wav",
                "layers": [{"path": "../evil.wav"}]
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("outside the working directory"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The pulse is a fader, so it must be reported on the receipt.
    #[tokio::test]
    async fn the_receipt_reports_each_layers_pulse_and_gain() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_layer(&mut ctx, "bed.wav", 110.0, 1.0, 0.3).await;
        let result = crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "mix",
                "file_path": "pulsed.wav",
                "layers": [{"path": "bed.wav", "gain": 0.8, "pulse": {"rate": 0.5, "depth": 0.2}}]
            }),
        )
        .await
        .unwrap();
        let layer = &result["layers"][0];
        assert_eq!(layer["path"], "bed.wav");
        assert_eq!(layer["gain"], 0.8);
        assert_eq!(layer["pulse"]["rate"], 0.5);
        assert_eq!(layer["pulse"]["depth"], 0.2);
        // Defaults are reported too, so the caller can see what it did not set.
        assert_eq!(result["fades"]["out"], 0.5);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Acceptance: the cochlea reads back the pitch a render actually put in.
    /// This is the round trip that justifies the module — synthesis wrote the tone,
    /// analysis finds it again.
    #[tokio::test]
    async fn analyze_recovers_the_pitch_a_render_wrote() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "tone.wav",
                "partials": [{"freq": 440.0, "amp": 1.0}],
                "duration": 0.5,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        let report = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "analyze", "file_path": "tone.wav"}),
        )
        .await
        .unwrap();
        assert_eq!(report["ok"], true);
        assert_eq!(report["silent"], false);
        assert_eq!(report["bands"], 48);
        let track = report["pitch_track"].as_array().unwrap();
        assert!(!track.is_empty());
        // Every reported frame must agree on 440Hz, within one ERB of it: the
        // cochlear resolution, not FFT resolution.
        for entry in track {
            let hz = entry["hz"]
                .as_f64()
                .expect("a tone is audible in every frame");
            assert!(
                (hz - 440.0).abs() < cochlea::erb(440.0),
                "frame {} read {hz}Hz",
                entry["frame"]
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// The receipt must name the filter bank, or the caller cannot tell what the
    /// numbers mean: bands, band centers, and the frame stride it reported.
    #[tokio::test]
    async fn the_analyze_receipt_reports_the_cochlea_it_used() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_layer(&mut ctx, "tone.wav", 220.0, 1.0, 0.2).await;
        let report = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "analyze", "file_path": "tone.wav", "bands": 24}),
        )
        .await
        .unwrap();
        assert_eq!(report["bands"], 24);
        assert_eq!(report["band_hz"].as_array().unwrap().len(), 24);
        assert!(report["cochlea"].as_str().unwrap().contains("24 bands"));
        // Band centers must climb, and stay under Nyquist at 8kHz.
        let centers = report["band_hz"].as_array().unwrap();
        for pair in centers.windows(2) {
            assert!(pair[0].as_u64().unwrap() < pair[1].as_u64().unwrap());
        }
        assert!(centers.last().unwrap().as_u64().unwrap() <= 4000);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A silent file must be reported as silent, not handed back as a picture of
    /// nothing with `ok: true` and no hint.
    #[tokio::test]
    async fn analyze_flags_a_silent_file() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "quiet.wav",
                "wave": "sine",
                "peak": 0.0,
                "duration": 0.1,
                "sample_rate": 8000,
            }),
        )
        .await
        .unwrap();
        let report = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "analyze", "file_path": "quiet.wav"}),
        )
        .await
        .unwrap();
        assert_eq!(report["silent"], true);
        assert!(
            report["pitch_track"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["hz"].is_null())
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A long file must not dump thousands of frames into the context: the pitch
    /// track is sampled evenly and says how.
    #[tokio::test]
    async fn a_long_file_reports_a_sampled_pitch_track() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_layer(&mut ctx, "long.wav", 300.0, 1.0, 2.0).await;
        let report = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "analyze", "file_path": "long.wav", "frame": 256}),
        )
        .await
        .unwrap();
        let frames = report["frames"].as_u64().unwrap();
        let reported = report["pitch_track"].as_array().unwrap().len() as u64;
        assert!(
            frames > reported,
            "{frames} frames must be thinned to {reported}"
        );
        assert!(reported <= MAX_REPORTED_FRAMES as u64);
        // The stride has to be reported, or the frame numbers are meaningless.
        assert!(report["frame_stride"].as_u64().unwrap() >= 1);
        std::fs::remove_dir_all(dir).ok();
    }

    /// The band count is the caller's knob and must be bounded, with a remedy.
    #[tokio::test]
    async fn an_out_of_range_band_count_is_refused_with_its_bounds() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        render_layer(&mut ctx, "tone.wav", 220.0, 1.0, 0.1).await;
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "analyze", "file_path": "tone.wav", "bands": 2}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("8"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Analyzing something that is not there has to point at `render`, the same way
    /// `inspect` does.
    #[tokio::test]
    async fn analyzing_a_missing_file_names_the_remedy() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "analyze", "file_path": "nope.wav"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("render"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The cochlea on real rendered audio, printed rather than asserted: the only
    /// honest way to check an analysis is to look at what it says about a file you
    /// chose. Ignored by default so `cargo test` stays fast and side-effect free.
    ///
    /// Run with: `cargo test --bins renders_a_cochleagram_of_real_audio -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "prints a cochleagram of rendered audio for manual reading"]
    async fn renders_a_cochleagram_of_real_audio() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        // A harmonic series with falling amplitude: bright, and with structure the
        // filter bank has to separate rather than smear.
        crate::tools::dispatch(
            &mut ctx,
            &json!({
                "tool": "sound",
                "action": "render",
                "file_path": "cochlea_demo.wav",
                "partials": [
                    {"freq": 220.0, "amp": 1.0},
                    {"freq": 440.0, "amp": 0.6},
                    {"freq": 880.0, "amp": 0.3},
                    {"freq": 1760.0, "amp": 0.15}
                ],
                "duration": 1.0,
                "sample_rate": 44100
            }),
        )
        .await
        .unwrap();

        let report = crate::tools::dispatch(
            &mut ctx,
            &json!({"tool": "sound", "action": "analyze", "file_path": "cochlea_demo.wav"}),
        )
        .await
        .unwrap();
        println!("cochlea:     {}", report["cochlea"].as_str().unwrap());
        println!("cochleagram: {}", report["cochleagram"].as_str().unwrap());
        println!("band centers: {:?}", report["band_hz"].as_array().unwrap());
        println!("pitch track:");
        for entry in report["pitch_track"].as_array().unwrap() {
            println!("  frame {:4} -> {:?}", entry["frame"], entry["hz"].as_f64());
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// The tool must be advertised, or it will never be used.
    #[test]
    fn the_schema_is_part_of_the_advertised_tools() {
        let config = crate::config::Config {
            base_url: String::new(),
            model: String::new(),
            thinking: Default::default(),
            thinking_style: Default::default(),
            vision: Default::default(),
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            api_key: None,
            workdir: std::env::temp_dir(),
            home: std::env::temp_dir(),
            initial_message: None,
            settings: Default::default(),
            persona: Default::default(),
            offline: false,
            skills: Default::default(),
        };
        let schemas = crate::tools::tool_schemas(&config);
        let names: Vec<&str> = schemas
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["tool"].as_str())
            .collect();
        assert!(names.contains(&"sound"), "advertised: {names:?}");
    }
}
