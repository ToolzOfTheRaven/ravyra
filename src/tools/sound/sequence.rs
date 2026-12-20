//! Sequencing: arranging rendered stems into a song on a timeline.
//!
//! `render` makes one sound; `mix` sums a handful of files at fixed offsets.
//! This is the third rung: a *track*. A tempo, a chord progression that cycles
//! once per bar, sections that say what is playing where, and a drum grid laid
//! out on the sixteenth-note pulse. The stems still come from `render` — this
//! module only decides when each of them speaks.
//!
//! The DSP stays in the open, like the rest of the module. Pitch-shifting an arp
//! note is resampling, the intro filter is a one-pole lowpass, and the glue is a
//! `tanh`. No audio crate and no black box: the same arguments give the same
//! bytes, and every number in the receipt can be traced back here.

use anyhow::{anyhow, Context as _};
use serde_json::{json, Value};

use super::{mix, synth, wav};

const TAU: f64 = std::f64::consts::TAU;

/// Tempo bounds, in BPM. Below 20 a beat stops being a beat, and above 300 the
/// sixteenth grid lands inside one sample window.
pub const MIN_BPM: f64 = 20.0;
pub const MAX_BPM: f64 = 300.0;
/// Longest arrangement, in bars.
pub const MAX_BARS: u32 = 512;
/// Ceiling on sections, so a runaway loop cannot read the whole disk.
pub const MAX_SECTIONS: usize = 64;
/// Ceiling on arp notes per chord.
pub const MAX_ARP_NOTES: usize = 32;
/// Steps per bar on the drum grid: sixteenth notes in 4/4.
pub const STEPS_PER_BAR: u32 = 16;
/// Fixed sub-bass level. The bass stems are already rendered hot, so this is a
/// balance knob rather than a gain stage.
pub const BASS_GAIN: f64 = 0.42;
/// Fixed drum level. The kit stems are rendered as whole hits, so their balance
/// against the pads is one knob rather than four.
pub const DRUM_GAIN: f64 = 1.0;
/// Soft-clip drive for the glue pass.
const GLUE_DRIVE: f64 = 1.3;
/// Defaults, so a bare `sequence` call with stems still makes a song.
const DEFAULT_BPM: f64 = 100.0;
const DEFAULT_BARS: u32 = 25;
const DEFAULT_PAD_GAIN: f64 = 0.24;
const DEFAULT_ARP_GAIN: f64 = 0.15;
const DEFAULT_FADE_IN: f64 = 0.4;
const DEFAULT_FADE_OUT: f64 = 2.5;
const DEFAULT_PEAK: f64 = 0.95;

/// One bar of harmony: the pad stem, the bass stem, and the arp notes.
///
/// The arp is stored as frequencies rather than as more stems, so a chord can
/// carry a melody it does not have a file for. `sequence` pitch-shifts the lead
/// onto each of them in turn.
#[derive(Debug, Clone)]
pub struct Chord {
    pub pad: Vec<f64>,
    pub bass: Vec<f64>,
    pub arp: Vec<f64>,
}

/// The drum voices, in grid order. Each one is a whole stem: a kick is not a
/// sine with an envelope, it is a rendered hit placed on a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrumVoice {
    Kick,
    Snare,
    Hat,
    OpenHat,
}

impl DrumVoice {
    /// The field name this voice is read from, for error messages.
    fn field(self) -> &'static str {
        match self {
            DrumVoice::Kick => "kick",
            DrumVoice::Snare => "snare",
            DrumVoice::Hat => "hat",
            DrumVoice::OpenHat => "open_hat",
        }
    }

    /// This voice's samples out of a kit.
    fn stem(self, kit: &Kit) -> &[f64] {
        match self {
            DrumVoice::Kick => &kit.kick,
            DrumVoice::Snare => &kit.snare,
            DrumVoice::Hat => &kit.hat,
            DrumVoice::OpenHat => &kit.open_hat,
        }
    }
}

/// The four drum stems. A voice left out is simply never scheduled.
#[derive(Debug, Clone, Default)]
pub struct Kit {
    pub kick: Vec<f64>,
    pub snare: Vec<f64>,
    pub hat: Vec<f64>,
    pub open_hat: Vec<f64>,
}

/// The lead stem plus the pitch it was rendered at, so arp notes can be derived
/// as ratios rather than as new files.
#[derive(Debug, Clone, Default)]
pub struct Lead {
    pub samples: Vec<f64>,
    pub reference_hz: f64,
}

/// What plays over a run of bars.
///
/// A section is deliberately blunt: pad level, and yes/no for bass, drums and
/// arp. Anything subtler belongs in the stems, not here — this module arranges,
/// it does not perform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Section {
    pub bars: u32,
    pub pad_gain: f64,
    pub bass: bool,
    pub drums: bool,
    /// Arp notes per bar, spread evenly. `0` means no arp.
    pub arp_steps: u32,
    pub arp_gain: f64,
    /// Lowpass cutoff in Hz for this section's pad, or `None` to leave it open.
    pub lowpass: Option<f64>,
}

/// The arrangement the reference track used: a filtered two-bar intro, the bass
/// entering, the groove, an arp-only breakdown, the main arp, and one closing
/// bar. Sums to 25 bars, which at 100 BPM is exactly 60 seconds.
pub fn default_sections() -> Vec<Section> {
    vec![
        Section {
            bars: 2,
            pad_gain: 0.3,
            bass: false,
            drums: false,
            arp_steps: 0,
            arp_gain: 0.0,
            lowpass: Some(900.0),
        },
        Section {
            bars: 2,
            pad_gain: 0.3,
            bass: true,
            drums: false,
            arp_steps: 0,
            arp_gain: 0.0,
            lowpass: Some(900.0),
        },
        Section {
            bars: 8,
            pad_gain: DEFAULT_PAD_GAIN,
            bass: true,
            drums: true,
            arp_steps: 0,
            arp_gain: 0.0,
            lowpass: None,
        },
        Section {
            bars: 4,
            pad_gain: DEFAULT_PAD_GAIN,
            bass: true,
            drums: false,
            arp_steps: 8,
            arp_gain: 0.2,
            lowpass: None,
        },
        Section {
            bars: 8,
            pad_gain: DEFAULT_PAD_GAIN,
            bass: true,
            drums: true,
            arp_steps: STEPS_PER_BAR,
            arp_gain: DEFAULT_ARP_GAIN,
            lowpass: None,
        },
        Section {
            bars: 1,
            pad_gain: 0.3,
            bass: true,
            drums: false,
            arp_steps: 0,
            arp_gain: 0.0,
            lowpass: Some(600.0),
        },
    ]
}

/// A validated arrangement: the stems, the sections, and the shared sample rate.
pub struct Arrangement {
    pub chords: Vec<Chord>,
    pub kit: Kit,
    pub lead: Lead,
    pub sections: Vec<Section>,
    pub bpm: f64,
    pub bars: u32,
    pub sample_rate: u32,
    pub fade_in: f64,
    pub fade_out: f64,
    pub peak: f64,
}

impl Arrangement {
    /// One beat, in seconds.
    pub fn beat_secs(&self) -> f64 {
        60.0 / self.bpm
    }

    /// One bar of 4/4, in seconds.
    pub fn bar_secs(&self) -> f64 {
        4.0 * self.beat_secs()
    }

    /// The chord playing on `bar`. The progression cycles, so 25 bars over four
    /// chords simply ends mid-loop rather than needing a 25-entry list.
    pub fn chord_for(&self, bar: u32) -> &Chord {
        &self.chords[(bar as usize) % self.chords.len()]
    }

    /// Render the whole arrangement onto one timeline.
    ///
    /// Fails rather than writing silence: an empty result means the sections or
    /// the stems were wrong, and a silent file would leave the caller guessing.
    pub fn render(&self) -> anyhow::Result<Vec<f64>> {
        let total = to_frames(self.bars as f64 * self.bar_secs(), self.sample_rate);
        anyhow::ensure!(
            total > 0,
            "the arrangement is empty — give it bars and a bpm that produce audio"
        );

        let mut out = vec![0.0f64; total];
        for (start_bar, section) in section_offsets(&self.sections) {
            for bar in start_bar..start_bar + section.bars {
                self.add_bar(&mut out, &section, bar);
            }
        }

        fade_edges(&mut out, self.fade_in, self.fade_out, self.sample_rate);
        let loudest = out.iter().fold(0.0f64, |acc, value| acc.max(value.abs()));
        anyhow::ensure!(
            loudest > f64::EPSILON,
            "the arrangement came out silent — check the section gains and that the stems hold audio"
        );
        synth::normalize(&mut out, self.peak);
        glue(&mut out);
        Ok(out)
    }

    /// Add one bar's worth of pad, bass, drums and arp.
    fn add_bar(&self, out: &mut [f64], section: &Section, bar: u32) {
        let chord = self.chord_for(bar);
        let bar_start = bar as f64 * self.bar_secs();
        let start = to_frames(bar_start, self.sample_rate);

        let pad = filtered_pad(chord, section.lowpass, self.sample_rate);
        add(out, &pad, start, section.pad_gain);

        if section.bass {
            add(out, &chord.bass, start, BASS_GAIN);
        }
        if section.drums {
            self.add_drums(out, bar_start);
        }
        self.add_arp(out, section, chord, bar_start);
    }

    /// Place every drum hit this bar schedules.
    fn add_drums(&self, out: &mut [f64], bar_start: f64) {
        for event in bar_drum_events(bar_start, self.beat_secs()) {
            let samples = event.voice.stem(&self.kit);
            if samples.is_empty() {
                continue;
            }
            let start = to_frames(event.at_secs, self.sample_rate);
            add(out, samples, start, DRUM_GAIN);
        }
    }

    /// Walk the chord's arp notes across the bar, pitch-shifting the lead onto
    /// each one.
    fn add_arp(&self, out: &mut [f64], section: &Section, chord: &Chord, bar_start: f64) {
        if section.arp_steps == 0 || chord.arp.is_empty() || self.lead.samples.is_empty() {
            return;
        }
        let spacing = self.bar_secs() / section.arp_steps as f64;
        for step in 0..section.arp_steps {
            let note = chord.arp[(step as usize) % chord.arp.len()];
            let voice = pitch_shift(&self.lead.samples, note / self.lead.reference_hz);
            let at = bar_start + step as f64 * spacing;
            add(
                out,
                &voice,
                to_frames(at, self.sample_rate),
                section.arp_gain,
            );
        }
    }
}

/// A drum hit: which voice, and when it starts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrumEvent {
    pub voice: DrumVoice,
    pub at_secs: f64,
}

/// Lay out one bar of the grid: kick on every beat, snare on 2 and 4, closed hat
/// on every eighth, open hat on the offbeats.
///
/// Sixteenth-note resolution rather than a fixed pattern, so a section that wants
/// a different feel is a different function rather than a special case here.
pub fn bar_drum_events(bar_start_secs: f64, beat_secs: f64) -> Vec<DrumEvent> {
    let step = beat_secs / STEPS_PER_BAR as f64 * 4.0;
    let mut events = Vec::new();
    for index in 0..STEPS_PER_BAR {
        let at = bar_start_secs + index as f64 * step;
        if index % 4 == 0 {
            events.push(DrumEvent {
                voice: DrumVoice::Kick,
                at_secs: at,
            });
        }
        if index % 8 == 4 {
            events.push(DrumEvent {
                voice: DrumVoice::Snare,
                at_secs: at,
            });
        }
        if index % 2 == 0 {
            events.push(DrumEvent {
                voice: DrumVoice::Hat,
                at_secs: at,
            });
        }
        if index % 4 == 2 {
            events.push(DrumEvent {
                voice: DrumVoice::OpenHat,
                at_secs: at,
            });
        }
    }
    events
}

/// Pair each section with the bar it starts on.
fn section_offsets(sections: &[Section]) -> Vec<(u32, Section)> {
    let mut out = Vec::with_capacity(sections.len());
    let mut cursor = 0u32;
    for &section in sections {
        out.push((cursor, section));
        cursor += section.bars;
    }
    out
}

/// The sections must tile the arrangement exactly, or bars are silently dropped.
fn check_sections_cover(sections: &[Section], bars: u32) -> anyhow::Result<()> {
    let covered: u32 = sections.iter().map(|section| section.bars).sum();
    anyhow::ensure!(
        covered == bars,
        "the sections cover {covered} bars but the arrangement is {bars} — make the section bars add up"
    );
    Ok(())
}

/// The pad for a bar, optionally under the section's filter.
fn filtered_pad(chord: &Chord, cutoff: Option<f64>, sample_rate: u32) -> Vec<f64> {
    match cutoff {
        Some(hz) => lowpass(&chord.pad, hz, sample_rate),
        None => chord.pad.clone(),
    }
}

/// Frames for `secs` of audio at `sample_rate`.
fn to_frames(secs: f64, sample_rate: u32) -> usize {
    (secs * sample_rate as f64).round() as usize
}

/// Place `samples` at frame `start`, scaled by `gain`.
///
/// A layer that starts past the end is dropped and one that runs past the end is
/// truncated: a track has a length, and the last bar is allowed to run out of it.
fn add(out: &mut [f64], samples: &[f64], start: usize, gain: f64) {
    if start >= out.len() {
        return;
    }
    let end = start.saturating_add(samples.len()).min(out.len());
    for (offset, slot) in out[start..end].iter_mut().enumerate() {
        *slot += samples[offset] * gain;
    }
}

/// One-pole lowpass: the intro's filter, and the cheapest honest one there is.
///
/// A brick-wall FFT filter would sound cleaner and cost a transform per bar; for
/// a pad under a sweep, the one-pole roll-off is indistinguishable and stays
/// readable in five lines.
pub fn lowpass(samples: &[f64], cutoff_hz: f64, sample_rate: u32) -> Vec<f64> {
    let nyquist = sample_rate as f64 / 2.0;
    let cutoff = cutoff_hz.clamp(1.0, nyquist);
    let alpha = 1.0 - (-TAU * cutoff / sample_rate as f64).exp();
    let mut out = Vec::with_capacity(samples.len());
    let mut previous = 0.0;
    for &sample in samples {
        previous += alpha * (sample - previous);
        out.push(previous);
    }
    out
}

/// Pitch-shift by resampling: `ratio` below 1 lowers, above 1 raises.
///
/// Linear interpolation, which is crude for a chord and right for a short pluck.
/// An arp note is a few hundred milliseconds, and the smearing is inaudible next
/// to the pitch change it buys.
pub fn pitch_shift(samples: &[f64], ratio: f64) -> Vec<f64> {
    if samples.is_empty() || !ratio.is_finite() || ratio <= 0.0 {
        return Vec::new();
    }
    if (ratio - 1.0).abs() < f64::EPSILON {
        return samples.to_vec();
    }
    let count = ((samples.len() as f64) / ratio).floor() as usize;
    let last = samples.len() - 1;
    (0..count)
        .map(|index| {
            let source = index as f64 * ratio;
            let position = (source as usize).min(last);
            let next = (position + 1).min(last);
            let blend = source - position as f64;
            samples[position] * (1.0 - blend) + samples[next] * blend
        })
        .collect()
}

/// Soft-clip the sum so the sub and the kick sit together without hard edges.
///
/// `tanh` rounds the peaks instead of chopping them, which is what a tape bus
/// does. The level is normalized before this runs, so the ceiling moves slightly
/// and the receipt reports the measured peak rather than the requested one.
fn glue(samples: &mut [f64]) {
    let ceiling = GLUE_DRIVE.tanh();
    for sample in samples.iter_mut() {
        *sample = (*sample * GLUE_DRIVE).tanh() / ceiling;
    }
}

/// Master fade-up and fade-down, reusing the mix module's fitting so two fades
/// longer than the track shrink together instead of overlapping.
fn fade_edges(samples: &mut [f64], fade_in: f64, fade_out: f64, sample_rate: u32) {
    let total = samples.len();
    let (lead, tail) = mix::fit_fade_frames(fade_in, fade_out, total, sample_rate);
    for (index, sample) in samples.iter_mut().enumerate() {
        *sample *= if lead > 0 && index < lead {
            index as f64 / lead as f64
        } else if tail > 0 && index + tail >= total {
            (total - index) as f64 / tail as f64
        } else {
            1.0
        };
    }
}

/// Read one stem, folding the path reason into the label so the caller sees a
/// remedy rather than a bare "outside the working directory".
fn read_stem(
    ctx: &crate::tools::ToolContext,
    name: &str,
    label: &str,
) -> anyhow::Result<(Vec<f64>, u32)> {
    let resolved = ctx
        .resolve_path(&json!({"file_path": name}))
        .map_err(|error| anyhow!("{label} ({name}): {error}"))?;
    let bytes =
        std::fs::read(&resolved).with_context(|| format!("{label} ({name}) — render it first"))?;
    wav::decode_wav(&bytes).with_context(|| format!("{label} ({name})"))
}

/// Every stem must agree on a sample rate, or the track is quietly detuned.
#[derive(Default)]
struct RateGuard {
    expected: Option<u32>,
}

impl RateGuard {
    fn check(&mut self, label: &str, name: &str, rate: u32) -> anyhow::Result<()> {
        match self.expected {
            None => self.expected = Some(rate),
            Some(expected) => anyhow::ensure!(
                rate == expected,
                "{label} ({name}) is {rate}Hz but the arrangement is {expected}Hz — re-render it at the same rate"
            ),
        }
        Ok(())
    }

    fn take(self) -> u32 {
        self.expected.unwrap_or(synth::DEFAULT_SAMPLE_RATE)
    }
}

/// Parse and validate a `sequence` call, reading every stem it names.
pub fn parse_arrangement(
    ctx: &crate::tools::ToolContext,
    call: &Value,
) -> anyhow::Result<Arrangement> {
    let bpm = check_bpm(call["bpm"].as_f64().unwrap_or(DEFAULT_BPM))?;
    let bars = check_bars(call["bars"].as_u64().unwrap_or(DEFAULT_BARS as u64))?;
    // One guard for the whole arrangement: every stem, kit voice and lead must
    // land on the same rate, and a mismatch anywhere detunes the whole track.
    let mut rates = RateGuard::default();
    let chords = parse_chords(ctx, call, &mut rates)?;
    let kit = parse_kit(ctx, call, &mut rates)?;
    let lead = parse_lead(ctx, call, &mut rates)?;
    let sections = parse_sections(call)?;
    check_sections_cover(&sections, bars)?;

    let fade_in = mix::check_secs(
        call["fade_in"].as_f64().unwrap_or(DEFAULT_FADE_IN),
        "fade_in",
    )?;
    let fade_out = mix::check_secs(
        call["fade_out"].as_f64().unwrap_or(DEFAULT_FADE_OUT),
        "fade_out",
    )?;
    let peak = call["peak"]
        .as_f64()
        .unwrap_or(DEFAULT_PEAK)
        .clamp(0.0, 1.0);

    Ok(Arrangement {
        chords,
        kit,
        lead,
        sections,
        bpm,
        bars,
        sample_rate: rates.take(),
        fade_in,
        fade_out,
        peak,
    })
}

/// Parse the chord progression: one entry per chord, cycled across the bars.
fn parse_chords(
    ctx: &crate::tools::ToolContext,
    call: &Value,
    rates: &mut RateGuard,
) -> anyhow::Result<Vec<Chord>> {
    let entries = call["chords"].as_array().context(
        "sequence needs a `chords` array — one entry per chord, e.g. \
         [{\"pad\": \"pad_am.wav\", \"bass\": \"bass_a.wav\", \"arp\": [440.0, 523.25]}]",
    )?;
    anyhow::ensure!(
        !entries.is_empty(),
        "sequence needs at least one chord — a progression of nothing is silence"
    );

    let mut out = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let label = format!("chords[{index}]");
        let pad_name = entry["pad"].as_str().with_context(|| {
            format!("{label} is missing a 'pad' — the WAV file for this chord's pad")
        })?;
        let (pad, pad_rate) = read_stem(ctx, pad_name, &label)?;
        rates.check(&label, pad_name, pad_rate)?;

        let bass_name = entry["bass"].as_str().with_context(|| {
            format!("{label} is missing a 'bass' — the WAV file for this chord's sub")
        })?;
        let (bass, bass_rate) = read_stem(ctx, bass_name, &label)?;
        rates.check(&label, bass_name, bass_rate)?;

        let arp = parse_arp(entry, index)?;
        out.push(Chord { pad, bass, arp });
    }
    Ok(out)
}

/// Parse one chord's arp frequencies.
pub fn parse_arp(entry: &Value, index: usize) -> anyhow::Result<Vec<f64>> {
    let Some(notes) = entry["arp"].as_array() else {
        return Ok(Vec::new());
    };
    anyhow::ensure!(
        notes.len() <= MAX_ARP_NOTES,
        "chords[{index}] has {} arp notes — the ceiling is {MAX_ARP_NOTES}",
        notes.len()
    );
    let mut out = Vec::with_capacity(notes.len());
    for (position, note) in notes.iter().enumerate() {
        let hz = note.as_f64().with_context(|| {
            format!("chords[{index}].arp[{position}] must be a frequency in Hz")
        })?;
        synth::check_freq(hz).with_context(|| format!("chords[{index}].arp[{position}]"))?;
        out.push(hz);
    }
    Ok(out)
}

/// Parse the drum kit. Every voice is optional, so a track can be pads and bass
/// alone, or a kick with nothing else.
fn parse_kit(
    ctx: &crate::tools::ToolContext,
    call: &Value,
    rates: &mut RateGuard,
) -> anyhow::Result<Kit> {
    let object = &call["kit"];
    anyhow::ensure!(
        !object.is_null(),
        "sequence needs a `kit` object naming the drum stems, e.g. \
         {{\"kick\": \"drum_kick.wav\", \"snare\": \"drum_snare.wav\"}}"
    );
    let mut kit = Kit::default();
    for voice in [
        DrumVoice::Kick,
        DrumVoice::Snare,
        DrumVoice::Hat,
        DrumVoice::OpenHat,
    ] {
        let Some(name) = object[voice.field()].as_str() else {
            continue;
        };
        let (samples, rate) = read_stem(ctx, name, &format!("kit.{}", voice.field()))?;
        rates.check(&format!("kit.{}", voice.field()), name, rate)?;
        match voice {
            DrumVoice::Kick => kit.kick = samples,
            DrumVoice::Snare => kit.snare = samples,
            DrumVoice::Hat => kit.hat = samples,
            DrumVoice::OpenHat => kit.open_hat = samples,
        }
    }
    anyhow::ensure!(
        !kit.kick.is_empty()
            || !kit.snare.is_empty()
            || !kit.hat.is_empty()
            || !kit.open_hat.is_empty(),
        "the kit names no readable stem — point at least one voice at a WAV file"
    );
    Ok(kit)
}

/// Parse the optional lead stem, with the pitch it was rendered at.
fn parse_lead(
    ctx: &crate::tools::ToolContext,
    call: &Value,
    rates: &mut RateGuard,
) -> anyhow::Result<Lead> {
    let Some(object) = call["lead"].as_object() else {
        return Ok(Lead::default());
    };
    let Some(name) = object["path"].as_str() else {
        anyhow::bail!("lead is missing a 'path' — the WAV file the arp is built from");
    };
    let (samples, rate) = read_stem(ctx, name, "lead")?;
    rates.check("lead", name, rate)?;
    let reference_hz = synth::check_freq(object["reference_hz"].as_f64().unwrap_or(440.0))?;
    Ok(Lead {
        samples,
        reference_hz,
    })
}

/// Parse the sections, falling back to the reference arrangement when the caller
/// did not name any.
pub fn parse_sections(call: &Value) -> anyhow::Result<Vec<Section>> {
    let Some(entries) = call["sections"].as_array() else {
        return Ok(default_sections());
    };
    anyhow::ensure!(
        !entries.is_empty() && entries.len() <= MAX_SECTIONS,
        "sections must hold between 1 and {MAX_SECTIONS} entries"
    );

    let mut out = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let label = format!("sections[{index}]");
        let bars = entry["bars"].as_u64().with_context(|| {
            format!("{label} is missing a 'bars' count — how many bars this section covers")
        })?;
        anyhow::ensure!(
            bars >= 1 && bars <= MAX_BARS as u64,
            "{label} covers {bars} bars — pass a whole number between 1 and {MAX_BARS}"
        );
        let lowpass = match &entry["lowpass"] {
            Value::Null => None,
            other => Some(synth::check_freq(other.as_f64().with_context(|| {
                format!("{label}.lowpass must be a cutoff in Hz")
            })?)?),
        };
        out.push(Section {
            bars: bars as u32,
            pad_gain: check_gain(
                entry["pad_gain"].as_f64().unwrap_or(DEFAULT_PAD_GAIN),
                index,
            )?,
            bass: entry["bass"].as_bool().unwrap_or(true),
            drums: entry["drums"].as_bool().unwrap_or(true),
            arp_steps: entry["arp_steps"].as_u64().unwrap_or(0) as u32,
            arp_gain: check_gain(
                entry["arp_gain"].as_f64().unwrap_or(DEFAULT_ARP_GAIN),
                index,
            )?,
            lowpass,
        });
    }
    Ok(out)
}

fn check_gain(value: f64, index: usize) -> anyhow::Result<f64> {
    anyhow::ensure!(
        value.is_finite() && (0.0..=10.0).contains(&value),
        "sections[{index}] gain {value} is out of range — pass a number between 0 and 10 (0 mutes it)"
    );
    Ok(value)
}

fn check_bpm(value: f64) -> anyhow::Result<f64> {
    anyhow::ensure!(
        value.is_finite() && (MIN_BPM..=MAX_BPM).contains(&value),
        "bpm {value} is out of range — pass a tempo between {MIN_BPM} and {MAX_BPM}"
    );
    Ok(value)
}

fn check_bars(value: u64) -> anyhow::Result<u32> {
    anyhow::ensure!(
        (1..=MAX_BARS as u64).contains(&value),
        "bars {value} is out of range — pass a whole number between 1 and {MAX_BARS}"
    );
    Ok(value as u32)
}

/// The receipt's section summary: what each section covers and what plays in it.
pub(super) fn section_receipt(sections: &[Section]) -> Vec<Value> {
    section_offsets(sections)
        .into_iter()
        .map(|(start, section)| {
            json!({
                "start_bar": start,
                "bars": section.bars,
                "pad_gain": section.pad_gain,
                "bass": section.bass,
                "drums": section.drums,
                "arp_steps": section.arp_steps,
                "arp_gain": section.arp_gain,
                "lowpass_hz": section.lowpass,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_lays_four_on_the_floor() {
        // 100 BPM: one beat is 0.6s, so a bar is 2.4s.
        let events = bar_drum_events(0.0, 0.6);
        let count = |voice: DrumVoice| events.iter().filter(|event| event.voice == voice).count();
        assert_eq!(count(DrumVoice::Kick), 4, "a kick on every beat");
        assert_eq!(count(DrumVoice::Snare), 2, "snares on 2 and 4");
        assert_eq!(count(DrumVoice::Hat), 8, "closed hats on the eighths");
        assert_eq!(count(DrumVoice::OpenHat), 4, "open hats on the offbeats");
    }

    #[test]
    fn the_grid_starts_where_the_bar_starts() {
        let events = bar_drum_events(4.8, 0.6);
        let first = events
            .iter()
            .map(|event| event.at_secs)
            .fold(f64::MAX, f64::min);
        assert!((first - 4.8).abs() < 1e-9, "first hit at {first}");
    }

    #[test]
    fn pitch_shift_by_one_is_transparent() {
        let samples = vec![0.25, -0.5, 1.0, 0.0];
        assert_eq!(pitch_shift(&samples, 1.0), samples);
    }

    /// Halving the ratio doubles the length: the same audio, played slower, so
    /// lower. That is the whole claim of the resampler.
    #[test]
    fn a_lower_ratio_stretches_the_sample() {
        let samples: Vec<f64> = (0..100).map(|index| (index as f64).sin()).collect();
        let lowered = pitch_shift(&samples, 0.5);
        assert_eq!(lowered.len(), 200, "twice as long");
        assert_ne!(lowered, samples);
    }

    #[test]
    fn pitch_shift_rejects_a_nonsensical_ratio() {
        assert!(pitch_shift(&[1.0, 2.0], 0.0).is_empty());
        assert!(pitch_shift(&[1.0, 2.0], -1.0).is_empty());
        assert!(pitch_shift(&[], 1.0).is_empty());
    }

    /// The intro filter has to actually darken something, measured on the samples
    /// rather than on the coefficient.
    #[test]
    fn a_lowpass_darkens_a_bright_signal() {
        // Alternating samples at 8kHz are a 4kHz square: the brightest thing here.
        let bright: Vec<f64> = (0..2000)
            .map(|index| if index % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let dark = lowpass(&bright, 200.0, 8000);
        let rms =
            |slice: &[f64]| (slice.iter().map(|v| v * v).sum::<f64>() / slice.len() as f64).sqrt();
        assert!(
            rms(&dark) < rms(&bright) * 0.2,
            "the filter barely did anything"
        );
        assert_eq!(dark.len(), bright.len(), "the filter keeps the length");
    }

    #[test]
    fn a_transparent_lowpass_leaves_the_signal_alone() {
        let samples = vec![0.5, -0.25, 1.0];
        let filtered = lowpass(&samples, 20_000.0, 44_100);
        for (before, after) in samples.iter().zip(&filtered) {
            assert!((before - after).abs() < 0.5, "{before} became {after}");
        }
    }

    #[test]
    fn sections_tile_the_arrangement_in_order() {
        let sections = vec![
            Section {
                bars: 2,
                pad_gain: 0.3,
                bass: false,
                drums: false,
                arp_steps: 0,
                arp_gain: 0.0,
                lowpass: None,
            },
            Section {
                bars: 3,
                pad_gain: 0.3,
                bass: true,
                drums: true,
                arp_steps: 0,
                arp_gain: 0.0,
                lowpass: None,
            },
        ];
        let offsets = section_offsets(&sections);
        assert_eq!(offsets[0].0, 0);
        assert_eq!(
            offsets[1].0, 2,
            "the second section starts where the first ended"
        );
    }

    #[test]
    fn sections_that_miss_bars_are_refused_with_both_numbers() {
        let err = check_sections_cover(&default_sections(), 20)
            .unwrap_err()
            .to_string();
        assert!(err.contains("25"), "{err}");
        assert!(err.contains("20"), "{err}");
    }

    #[test]
    fn the_default_sections_sum_to_a_full_minute_at_100bpm() {
        let covered: u32 = default_sections().iter().map(|section| section.bars).sum();
        let bar_secs = 4.0 * (60.0 / DEFAULT_BPM);
        assert_eq!(covered, DEFAULT_BARS);
        assert!((covered as f64 * bar_secs - 60.0).abs() < 1e-9);
    }

    /// A layer running past the end is truncated, not panicked over.
    #[test]
    fn a_layer_past_the_end_is_truncated() {
        let mut out = vec![0.0f64; 4];
        add(&mut out, &[1.0; 10], 2, 1.0);
        assert_eq!(out, vec![0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn a_layer_starting_past_the_end_is_dropped() {
        let mut out = vec![0.0f64; 4];
        add(&mut out, &[1.0; 4], 9, 1.0);
        assert!(out.iter().all(|value| *value == 0.0), "{out:?}");
    }

    #[test]
    fn the_glue_moves_the_ceiling_but_not_the_shape() {
        let mut samples = vec![1.0, -1.0, 0.0];
        glue(&mut samples);
        assert!(samples[0].abs() <= 1.0, "the glue must not overshoot");
        assert!(samples[2].abs() < 1e-12, "silence stays silent");
        assert!(samples[0] > samples[1], "the sign is preserved");
    }

    /// The fade ramps up from zero, leaves the middle alone, and ramps down. The
    /// last frame lands at `1/tail` rather than at zero: the gain reaches zero on
    /// the frame *after* the end, which is `mix`'s convention for a track that
    /// finishes rather than one that is cut off.
    #[test]
    fn fades_ramp_up_then_down() {
        let mut samples = vec![1.0; 100];
        fade_edges(&mut samples, 0.01, 0.01, 1000);
        assert_eq!(samples[0], 0.0, "the track starts from silence");
        assert!((samples[50] - 1.0).abs() < 1e-9, "the middle is untouched");
        // 0.01s at 1kHz is ten frames of fade on each leg.
        assert!(
            samples[95] > samples[99],
            "the tail must fall: {} -> {}",
            samples[95],
            samples[99]
        );
        assert!(
            samples[99] < 0.2,
            "the last frame must be nearly out: {}",
            samples[99]
        );
    }

    #[test]
    fn an_out_of_range_tempo_is_refused_with_its_bounds() {
        let err = check_bpm(900.0).unwrap_err().to_string();
        assert!(err.contains("300"), "{err}");
    }

    #[test]
    fn a_zero_bar_section_is_refused() {
        let entry = json!({"bars": 0, "pad_gain": 0.3});
        let err = parse_sections(&json!({"sections": [entry]}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sections[0]"), "{err}");
    }

    #[test]
    fn an_arp_note_without_a_frequency_is_refused_by_index() {
        let entry = json!({"arp": [440.0, "high"]});
        let err = parse_arp(&entry, 1).unwrap_err().to_string();
        assert!(err.contains("arp[1]"), "{err}");
    }

    #[test]
    fn a_chord_without_an_arp_is_just_a_pad_and_a_bass() {
        let entry = json!({"pad": "a.wav", "bass": "b.wav"});
        assert!(parse_arp(&entry, 0).unwrap().is_empty());
    }
}
