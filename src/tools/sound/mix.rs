//! Mixing: summing rendered WAV files into one track.
//!
//! `render` makes a sound; this makes a *mix*. Several files, each with its own
//! gain, start offset and optional slow tremolo, summed onto one timeline and
//! faded at the ends. The premise is the same as the rest of the module — a mix
//! is arithmetic on samples, so it is written out in the open rather than handed
//! to an audio crate.
//!
//! Layers are summed, not ducked or side-chained: this is a fader, not a DAW.
//! If two layers fight each other, the fix is their gains, not a compressor.

use std::path::Path;

use anyhow::{anyhow, Context as _};
use serde_json::{json, Value};

use super::{synth, wav};

const TAU: f64 = std::f64::consts::TAU;
/// Ceiling on layers per mix — enough for a real arrangement, low enough that a
/// runaway loop cannot read the whole disk.
pub const MAX_LAYERS: usize = 16;
/// Longest legal start offset or fade, in seconds.
pub const MAX_TIME_SECS: f64 = 60.0;
/// Tremolo faster than this stops being a pulse and becomes vibrato.
pub const MAX_PULSE_RATE: f64 = 50.0;

/// A slow tremolo on one layer: dip the level by `depth` at `rate` Hz.
///
/// The wave sits between 0 and 1 rather than -1 and 1, so a full-depth pulse
/// opens and closes like a fader instead of inverting the audio.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pulse {
    pub rate: f64,
    pub depth: f64,
}

impl Pulse {
    /// Level multiplier at `t` seconds into the layer.
    pub fn at(&self, t: f64) -> f64 {
        1.0 - self.depth * (0.5 + 0.5 * (TAU * self.rate * t).sin())
    }
}

/// One decoded layer, positioned on the mix timeline.
#[derive(Debug, Clone)]
pub struct Track {
    pub samples: Vec<f64>,
    pub gain: f64,
    /// Frames of silence before this layer starts.
    pub start: usize,
    pub pulse: Option<Pulse>,
}

impl Track {
    /// Level multiplier for this layer at its own frame `at`.
    fn gain_at(&self, at: usize, sample_rate: u32) -> f64 {
        match self.pulse {
            Some(pulse) => self.gain * pulse.at(at as f64 / sample_rate as f64),
            None => self.gain,
        }
    }
}

/// A validated mix: the tracks, the receipt rows, and the shared sample rate.
pub struct Mix {
    pub tracks: Vec<Track>,
    pub receipt: Vec<Value>,
    pub sample_rate: u32,
}

/// Sum the tracks onto one timeline, fade the ends, normalize to `peak`.
///
/// Returns the mixed samples and the gain that was applied. Fails rather than
/// writing silence: a mix that came out empty means the layers were wrong, and
/// a silent file would leave the caller guessing.
pub fn combine(
    tracks: &[Track],
    sample_rate: u32,
    fade_in: f64,
    fade_out: f64,
    peak: f64,
) -> anyhow::Result<(Vec<f64>, f64)> {
    let total = tracks
        .iter()
        .map(|track| track.start + track.samples.len())
        .max()
        .unwrap_or(0);
    anyhow::ensure!(
        total > 0,
        "the mix has no frames in it — every layer is empty"
    );

    let fades = fit_fade_frames(fade_in, fade_out, total, sample_rate);
    let mut out = vec![0.0f64; total];
    for (index, slot) in out.iter_mut().enumerate() {
        let mut sum = 0.0;
        for track in tracks {
            // `checked_sub` is the offset test: before a layer starts there is
            // nothing to add, and subtracting would underflow instead of 0.
            if let Some(at) = index.checked_sub(track.start) {
                if let Some(&sample) = track.samples.get(at) {
                    sum += sample * track.gain_at(at, sample_rate);
                }
            }
        }
        *slot = sum * fade_gain(index, total, fades);
    }

    let loudest = out.iter().fold(0.0f64, |acc, value| acc.max(value.abs()));
    anyhow::ensure!(
        loudest > f64::EPSILON,
        "the mix came out silent — check the layer gains, and that the files hold audio"
    );
    let gain = synth::normalize(&mut out, peak);
    Ok((out, gain))
}

/// Convert fade seconds into frame counts, shrinking them if they would overlap.
///
/// Two fades longer than the mix would leave no audible middle at all, so they
/// are scaled down proportionally and the release is padded back to the last
/// frame — the mix still ends at zero, it just does so sooner.
pub(super) fn fit_fade_frames(
    fade_in: f64,
    fade_out: f64,
    total: usize,
    sample_rate: u32,
) -> (usize, usize) {
    let sr = sample_rate as f64;
    let mut lead = ((fade_in * sr).round() as usize).min(total);
    let mut tail = ((fade_out * sr).round() as usize).min(total);
    if lead + tail > total {
        let scale = total as f64 / (lead + tail) as f64;
        lead = ((lead as f64) * scale).floor() as usize;
        tail = total.saturating_sub(lead);
    }
    (lead, tail)
}

/// Master fade level at frame `index` of `total`.
fn fade_gain(index: usize, total: usize, fades: (usize, usize)) -> f64 {
    let (lead, tail) = fades;
    if lead > 0 && index < lead {
        index as f64 / lead as f64
    } else if tail > 0 && index + tail >= total {
        (total - index) as f64 / tail as f64
    } else {
        1.0
    }
}

/// Parse and validate a `mix` call, reading every layer it names.
pub fn parse_mix(ctx: &crate::tools::ToolContext, call: &Value) -> anyhow::Result<Mix> {
    let entries = call["layers"].as_array().context(
        "mix needs a `layers` array — one entry per WAV file, e.g. [{\"path\": \"bed.wav\", \"gain\": 1.0}]",
    )?;
    anyhow::ensure!(
        !entries.is_empty(),
        "mix needs at least one layer — a mix of nothing is silence"
    );
    anyhow::ensure!(
        entries.len() <= MAX_LAYERS,
        "{} layers is too many — the ceiling is {MAX_LAYERS}",
        entries.len()
    );

    let mut tracks = Vec::with_capacity(entries.len());
    let mut receipt = Vec::with_capacity(entries.len());
    let mut sample_rate = None;

    for (index, entry) in entries.iter().enumerate() {
        let name = entry["path"].as_str().with_context(|| {
            format!("layers[{index}] is missing a 'path' — the WAV file to mix in")
        })?;
        // The underlying reason is folded into the message rather than left on
        // the error chain: callers see only the top level, and a remedy like
        // "outside the working directory" must not be one layer down.
        let resolved = ctx
            .resolve_path(&json!({"file_path": name}))
            .map_err(|error| anyhow!("layers[{index}] ({name}): {error}"))?;
        let (samples, rate) = read_layer(&resolved)
            .with_context(|| format!("layers[{index}] ({name})"))?;

        match sample_rate {
            None => sample_rate = Some(rate),
            Some(expected) => anyhow::ensure!(
                rate == expected,
                "layers[{index}] ({name}) is {rate}Hz but the mix is {expected}Hz — re-render it at the same rate"
            ),
        }

        let gain = check_gain(entry["gain"].as_f64().unwrap_or(1.0), index)?;
        let offset = check_secs(entry["offset"].as_f64().unwrap_or(0.0), "offset")
            .with_context(|| format!("layers[{index}]"))?;
        let pulse = parse_pulse(entry, index)?;
        let start = (offset * rate as f64).round() as usize;
        let frames = samples.len();

        tracks.push(Track {
            samples,
            gain,
            start,
            pulse,
        });
        receipt.push(json!({
            "path": name,
            "gain": gain,
            "offset_secs": offset,
            "frames": frames,
            "pulse": pulse.map(|p| json!({"rate": p.rate, "depth": p.depth})),
        }));
    }

    Ok(Mix {
        tracks,
        receipt,
        sample_rate: sample_rate.unwrap_or(synth::DEFAULT_SAMPLE_RATE),
    })
}

/// Read one layer's samples and sample rate.
fn read_layer(path: &Path) -> anyhow::Result<(Vec<f64>, u32)> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("reading {} — render it first", path.display()))?;
    wav::decode_wav(&bytes)
}

fn check_gain(value: f64, index: usize) -> anyhow::Result<f64> {
    anyhow::ensure!(
        value.is_finite() && (0.0..=10.0).contains(&value),
        "layers[{index}] gain {value} is out of range — pass a number between 0 and 10 (0 mutes the layer)"
    );
    Ok(value)
}

pub fn check_secs(value: f64, field: &str) -> anyhow::Result<f64> {
    anyhow::ensure!(
        value.is_finite() && (0.0..=MAX_TIME_SECS).contains(&value),
        "{field} {value} is out of range — pass seconds between 0 and {MAX_TIME_SECS}"
    );
    Ok(value)
}

/// Parse a layer's optional tremolo: `{rate, depth}`.
fn parse_pulse(entry: &Value, index: usize) -> anyhow::Result<Option<Pulse>> {
    match &entry["pulse"] {
        Value::Null => Ok(None),
        object => {
            let rate = object["rate"].as_f64().with_context(|| {
                format!("layers[{index}].pulse is missing a numeric 'rate' in Hz (dips per second)")
            })?;
            anyhow::ensure!(
                rate.is_finite() && (0.01..=MAX_PULSE_RATE).contains(&rate),
                "layers[{index}] pulse rate {rate} is out of range — pass Hz between 0.01 and {MAX_PULSE_RATE}"
            );
            let depth = object["depth"].as_f64().unwrap_or(0.5);
            anyhow::ensure!(
                depth.is_finite() && (0.0..=1.0).contains(&depth),
                "layers[{index}] pulse depth {depth} is out of range — pass 0..1 (1 dips all the way to silence)"
            );
            Ok(Some(Pulse { rate, depth }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(samples: Vec<f64>, gain: f64) -> Track {
        Track {
            samples,
            gain,
            start: 0,
            pulse: None,
        }
    }

    #[test]
    fn a_pulse_opens_and_closes_instead_of_inverting() {
        let pulse = Pulse {
            rate: 1.0,
            depth: 1.0,
        };
        // sin(0) is 0, so the level starts half open.
        assert!((pulse.at(0.0) - 0.5).abs() < 1e-12);
        // A quarter period later the dip bottoms out, and three quarters later
        // it is back at full.
        assert!(pulse.at(0.25) < 0.01, "deepest dip, got {}", pulse.at(0.25));
        assert!(pulse.at(0.75) > 0.99, "full open, got {}", pulse.at(0.75));
    }

    #[test]
    fn a_zero_depth_pulse_is_transparent() {
        let pulse = Pulse {
            rate: 3.0,
            depth: 0.0,
        };
        for t in [0.0, 0.13, 0.5, 1.7] {
            assert!((pulse.at(t) - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn fades_ramp_up_then_down() {
        let total = 100;
        let fades = (10, 20);
        assert!(fade_gain(0, total, fades) < 0.01);
        assert!((fade_gain(5, total, fades) - 0.5).abs() < 1e-9);
        assert_eq!(fade_gain(50, total, fades), 1.0, "the middle is untouched");
        assert_eq!(fade_gain(80, total, fades), 1.0);
        assert!(fade_gain(total - 1, total, fades) < 0.1);
    }

    /// Two fades longer than the mix would swallow it whole.
    #[test]
    fn fades_longer_than_the_mix_are_shrunk_to_fit() {
        let (lead, tail) = fit_fade_frames(5.0, 5.0, 60, 10);
        assert_eq!(lead + tail, 60, "the fades must not overlap");
        assert!(lead > 0 && tail > 0, "both legs survive");
    }

    #[test]
    fn a_fade_of_zero_adds_no_frames() {
        let (lead, tail) = fit_fade_frames(0.0, 0.0, 100, 8_000);
        assert_eq!((lead, tail), (0, 0));
    }

    /// The core claim of the module: layers add.
    #[test]
    fn two_layers_sum_onto_one_timeline() {
        let a = track(vec![1.0; 10], 1.0);
        let b = track(vec![0.5; 10], 1.0);
        let (out, _) = combine(&[a, b], 100, 0.0, 0.0, 1.0).unwrap();
        assert_eq!(out.len(), 10);
        assert!(out.iter().all(|v| (*v - 1.0).abs() < 1e-9), "{out:?}");
    }

    /// A shorter layer must leave the tail of the longer one intact.
    ///
    /// Compared as a ratio rather than absolutely: `combine` normalizes to the
    /// requested peak, so the raw sum is scaled on the way out. The relationship
    /// between the overlap and the tail is the claim, not the absolute value.
    #[test]
    fn a_short_layer_does_not_truncate_a_long_one() {
        let long = track(vec![1.0; 20], 1.0);
        let short = track(vec![1.0; 5], 1.0);
        let (out, _) = combine(&[long, short], 100, 0.0, 0.0, 1.0).unwrap();
        assert_eq!(out.len(), 20);
        let overlap = out[0];
        let tail = out[19];
        assert!(overlap > 0.0, "the overlap is gone: {overlap}");
        assert!(
            (overlap / tail - 2.0).abs() < 1e-9,
            "the overlap must be twice the tail, got {overlap} vs {tail}"
        );
    }

    /// An offset is silence first: the layer must not slide over the start.
    #[test]
    fn an_offset_leads_with_silence() {
        let mut layer = track(vec![1.0; 10], 1.0);
        layer.start = 4;
        let (out, _) = combine(&[layer], 100, 0.0, 0.0, 1.0).unwrap();
        assert_eq!(out.len(), 14);
        assert!(out[..4].iter().all(|v| *v == 0.0), "{}", out[0]);
        assert!((out[13] - 1.0).abs() < 1e-9);
    }

    /// Normalization must respect the requested peak even after summing.
    #[test]
    fn the_mix_lands_on_the_requested_peak() {
        let loud = track(vec![1.0, -1.0, 0.5], 1.0);
        let (out, gain) = combine(&[loud], 100, 0.0, 0.0, 0.5).unwrap();
        let loudest = out.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
        assert!((loudest - 0.5).abs() < 1e-9, "peak {loudest}");
        assert!((gain - 0.5).abs() < 1e-9);
    }

    /// Silence is a mistake worth naming, not a file worth writing.
    #[test]
    fn an_all_silent_mix_is_refused() {
        let quiet = track(vec![0.0; 8], 1.0);
        let err = combine(&[quiet], 100, 0.0, 0.0, 0.9)
            .unwrap_err()
            .to_string();
        assert!(err.contains("silent"), "{err}");
    }

    #[test]
    fn validation_reports_the_range_it_wanted() {
        let err = check_gain(11.0, 2).unwrap_err().to_string();
        assert!(err.contains("layers[2]"), "{err}");
        assert!(err.contains("0 and 10"), "{err}");
        let err = check_secs(-1.0, "offset").unwrap_err().to_string();
        assert!(err.contains("offset"), "{err}");
    }

    #[test]
    fn a_pulse_missing_its_rate_is_refused_by_index() {
        let entry = json!({"path": "a.wav", "pulse": {"depth": 0.5}});
        let err = parse_pulse(&entry, 3).unwrap_err().to_string();
        assert!(err.contains("layers[3]"), "{err}");
        assert!(err.contains("rate"), "{err}");
    }

    #[test]
    fn an_out_of_range_pulse_depth_is_refused() {
        let entry = json!({"path": "a.wav", "pulse": {"rate": 1.0, "depth": 5.0}});
        let err = parse_pulse(&entry, 0).unwrap_err().to_string();
        assert!(err.contains("depth"), "{err}");
    }
}
