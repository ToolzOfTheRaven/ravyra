//! Named sounds: little recipes of partials that make something recognizable.
//!
//! A preset is not a different engine, just a shorter way to say what the stack
//! should be. `bell` is four inharmonic partials with an exponential decay;
//! `rain` is filtered noise; `organ` is a harmonic series with a flat envelope.
//! Everything here funnels into [`crate::tools::sound::synth::Voice`].

use super::synth::{Curve, Envelope, NoiseSpec, Partial, Voice};
use anyhow::Context as _;

/// A preset's name, as the caller types it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Beep,
    Chime,
    Bell,
    Organ,
    Pluck,
    Laser,
    Sweep,
    Whoosh,
    Rain,
    Sub,
    Thump,
    Radio,
}

/// Every preset, in the order the schema advertises them.
pub const PRESETS: &[Preset] = &[
    Preset::Beep,
    Preset::Chime,
    Preset::Bell,
    Preset::Organ,
    Preset::Pluck,
    Preset::Laser,
    Preset::Sweep,
    Preset::Whoosh,
    Preset::Rain,
    Preset::Sub,
    Preset::Thump,
    Preset::Radio,
];

impl Preset {
    /// Parse a preset name, case-insensitively, with the full list as remedy.
    pub fn parse(name: &str) -> anyhow::Result<Self> {
        let wanted = name.trim().to_ascii_lowercase();
        PRESETS
            .iter()
            .copied()
            .find(|preset| preset.slug() == wanted)
            .with_context(|| {
                format!(
                    "unknown preset '{name}'. Available: {}",
                    PRESETS
                        .iter()
                        .map(|p| p.slug())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }

    /// The canonical lowercase name.
    pub fn slug(&self) -> &'static str {
        match self {
            Preset::Beep => "beep",
            Preset::Chime => "chime",
            Preset::Bell => "bell",
            Preset::Organ => "organ",
            Preset::Pluck => "pluck",
            Preset::Laser => "laser",
            Preset::Sweep => "sweep",
            Preset::Whoosh => "whoosh",
            Preset::Rain => "rain",
            Preset::Sub => "sub",
            Preset::Thump => "thump",
            Preset::Radio => "radio",
        }
    }

    /// One-line description, shown in the tool receipt so the caller knows what
    /// it asked for before it opens the file.
    pub fn blurb(&self) -> &'static str {
        match self {
            Preset::Beep => "single square-ish tone with a soft edge",
            Preset::Chime => "two bright partials, quick exponential decay",
            Preset::Bell => "inharmonic partials, long exponential decay",
            Preset::Organ => "flat harmonic series, sustained",
            Preset::Pluck => "bright harmonic stack decaying exponentially",
            Preset::Laser => "sine gliding fast from high to low",
            Preset::Sweep => "sine gliding from low to high",
            Preset::Whoosh => "filtered noise swelling and fading",
            Preset::Rain => "lowpassed noise, steady",
            Preset::Sub => "deep sine, no harmonics",
            Preset::Thump => "a low kick-like thump that glides down",
            Preset::Radio => "band-limited noise, buzzy",
        }
    }

    /// The envelope that makes this preset sound like its own name.
    ///
    /// A bell is not a bell because of its partials alone — it is a bell because
    /// those partials fall away exponentially. Without this, `bell` would render
    /// as a flat drone and the preset's own description would be a lie.
    pub fn envelope(&self) -> Envelope {
        match self {
            // Struck objects: instant attack, exponential fall to nothing.
            Preset::Bell => Envelope {
                attack: 0.001,
                decay: 2.0,
                sustain: 0.0,
                release: 0.2,
            },
            Preset::Chime => Envelope {
                attack: 0.001,
                decay: 0.4,
                sustain: 0.0,
                release: 0.1,
            },
            Preset::Pluck => Envelope {
                attack: 0.001,
                decay: 0.6,
                sustain: 0.0,
                release: 0.1,
            },
            // A kick is a hit: fast in, fast out, no tail.
            Preset::Thump => Envelope {
                attack: 0.001,
                decay: 0.15,
                sustain: 0.0,
                release: 0.05,
            },
            // The laser loses energy as it falls in pitch.
            Preset::Laser => Envelope {
                attack: 0.001,
                decay: 0.1,
                sustain: 0.5,
                release: 0.05,
            },
            // Swells in and out: the whoosh *is* the shape.
            Preset::Whoosh => Envelope {
                attack: 0.3,
                decay: 0.0,
                sustain: 1.0,
                release: 0.3,
            },
            // Sustained tones: soft edges, steady middle.
            Preset::Beep => Envelope {
                attack: 0.005,
                decay: 0.0,
                sustain: 1.0,
                release: 0.02,
            },
            Preset::Organ => Envelope {
                attack: 0.02,
                decay: 0.0,
                sustain: 1.0,
                release: 0.05,
            },
            Preset::Sweep => Envelope {
                attack: 0.01,
                decay: 0.0,
                sustain: 1.0,
                release: 0.1,
            },
            Preset::Rain => Envelope {
                attack: 0.2,
                decay: 0.0,
                sustain: 1.0,
                release: 0.2,
            },
            Preset::Sub => Envelope {
                attack: 0.01,
                decay: 0.0,
                sustain: 1.0,
                release: 0.05,
            },
            Preset::Radio => Envelope {
                attack: 0.01,
                decay: 0.0,
                sustain: 1.0,
                release: 0.05,
            },
        }
    }

    /// The ramp shape this preset wants: struck objects fall exponentially,
    /// sustained tones are linear.
    pub fn curve(&self) -> Curve {
        match self {
            Preset::Bell | Preset::Chime | Preset::Pluck | Preset::Thump | Preset::Laser => {
                Curve::Exponential
            }
            Preset::Beep
            | Preset::Organ
            | Preset::Sweep
            | Preset::Whoosh
            | Preset::Rain
            | Preset::Sub
            | Preset::Radio => Curve::Linear,
        }
    }

    /// Build the voice for `freq` Hz (the preset's nominal pitch).
    pub fn voice(&self, freq: f64) -> Voice {
        match self {
            // A square wave with one extra partial: bright but not harsh.
            Preset::Beep => Voice {
                partials: vec![
                    Partial::new(freq, 1.0),
                    Partial::new(freq * 2.0, 0.25),
                    Partial::new(freq * 3.0, 0.1),
                ],
                noise: None,
            },
            Preset::Chime => Voice {
                partials: vec![
                    Partial::new(freq, 1.0),
                    Partial::new(freq * 2.76, 0.6),
                    Partial::new(freq * 5.4, 0.25),
                ],
                noise: None,
            },
            // Real bells are inharmonic: these ratios are not multiples.
            Preset::Bell => Voice {
                partials: vec![
                    Partial::new(freq, 1.0),
                    Partial::new(freq * 2.0, 0.5),
                    Partial::new(freq * 2.4, 0.4),
                    Partial::new(freq * 3.0, 0.3),
                    Partial::new(freq * 4.45, 0.2),
                    Partial::new(freq * 5.33, 0.12),
                ],
                noise: None,
            },
            Preset::Organ => Voice {
                partials: vec![
                    Partial::new(freq, 1.0),
                    Partial::new(freq * 2.0, 0.6),
                    Partial::new(freq * 3.0, 0.45),
                    Partial::new(freq * 4.0, 0.3),
                    Partial::new(freq * 6.0, 0.18),
                    Partial::new(freq * 8.0, 0.1),
                ],
                noise: None,
            },
            Preset::Pluck => Voice {
                partials: vec![
                    Partial::new(freq, 1.0),
                    Partial::new(freq * 2.0, 0.7),
                    Partial::new(freq * 3.0, 0.5),
                    Partial::new(freq * 4.0, 0.35),
                    Partial::new(freq * 5.0, 0.25),
                    Partial::new(freq * 6.0, 0.18),
                    Partial::new(freq * 7.0, 0.12),
                    Partial::new(freq * 8.0, 0.08),
                ],
                noise: Some(NoiseSpec {
                    amount: 0.05,
                    lowpass: 0.4,
                    seed: 7,
                }),
            },
            // The glide lives in the partial itself: 16x down over the render.
            Preset::Laser => Voice {
                partials: vec![Partial {
                    freq: freq * 8.0,
                    amp: 1.0,
                    phase: 0.0,
                    glide_to: Some(freq * 0.5),
                }],
                noise: None,
            },
            Preset::Sweep => Voice {
                partials: vec![Partial {
                    freq,
                    amp: 1.0,
                    phase: 0.0,
                    glide_to: Some(freq * 4.0),
                }],
                noise: None,
            },
            Preset::Whoosh => Voice {
                partials: Vec::new(),
                noise: Some(NoiseSpec {
                    amount: 1.0,
                    lowpass: 0.15,
                    seed: 11,
                }),
            },
            Preset::Rain => Voice {
                partials: Vec::new(),
                noise: Some(NoiseSpec {
                    amount: 1.0,
                    lowpass: 0.25,
                    seed: 23,
                }),
            },
            Preset::Sub => Voice {
                partials: vec![Partial::new(freq.min(80.0), 1.0)],
                noise: None,
            },
            // A kick is a pitch drop, not a steady tone: the glide is the sound.
            // The glide floor stays under 60Hz so a thump reads as a hit, not a tone.
            Preset::Thump => Voice {
                partials: vec![Partial {
                    freq: freq.min(120.0) * 2.0,
                    amp: 1.0,
                    phase: 0.0,
                    glide_to: Some(freq.min(120.0) * 0.4),
                }],
                noise: None,
            },
            Preset::Radio => Voice {
                partials: Vec::new(),
                noise: Some(NoiseSpec {
                    amount: 1.0,
                    lowpass: 0.7,
                    seed: 31,
                }),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_preset_parses_and_builds_a_voice() {
        for preset in PRESETS {
            let parsed = Preset::parse(preset.slug()).unwrap();
            assert_eq!(&parsed, preset);
            let voice = parsed.voice(440.0);
            assert!(!voice.is_empty(), "{} renders nothing", preset.slug());
        }
    }

    #[test]
    fn parsing_is_case_insensitive_and_trims() {
        assert_eq!(Preset::parse("  BELL ").unwrap(), Preset::Bell);
        assert_eq!(Preset::parse("Radio").unwrap(), Preset::Radio);
    }

    /// The remedy has to list what exists, or the caller is guessing.
    #[test]
    fn an_unknown_preset_lists_the_available_ones() {
        let err = Preset::parse("kazoo").unwrap_err().to_string();
        assert!(err.contains("kazoo"), "{err}");
        assert!(err.contains("bell"), "{err}");
        assert!(err.contains("rain"), "{err}");
    }

    /// The bell's whole character is that its partials are not multiples.
    #[test]
    fn the_bell_is_inharmonic() {
        let voice = Preset::Bell.voice(200.0);
        assert!(
            voice
                .partials
                .iter()
                .skip(1)
                .any(|p| (p.freq / 200.0).fract() > 0.01),
            "a bell must not be a harmonic series: {voice:?}"
        );
    }

    /// A sub-bass has to stay low even if the caller asks for a high pitch.
    #[test]
    fn the_sub_stays_low() {
        assert!(Preset::Sub.voice(4_000.0).partials[0].freq <= 80.0);
    }

    /// The laser and the thump are glides, not fixed tones.
    #[test]
    fn the_laser_and_the_thump_glides_downward() {
        for preset in [Preset::Laser, Preset::Thump] {
            let voice = preset.voice(440.0);
            let partial = &voice.partials[0];
            assert!(
                partial.freq > partial.glide_to.unwrap(),
                "{} must glide down",
                preset.slug()
            );
        }
    }

    /// A thump has to stay in kick-drum territory whatever pitch is asked for.
    #[test]
    fn the_thump_stays_low() {
        let voice = Preset::Thump.voice(4_000.0);
        assert!(voice.partials[0].freq <= 240.0);
        assert!(voice.partials[0].glide_to.unwrap() < 60.0);
    }

    #[test]
    fn every_preset_has_a_blurb() {
        for preset in PRESETS {
            assert!(!preset.blurb().is_empty(), "{} has no blurb", preset.slug());
        }
    }

    /// Acceptance: a struck preset must actually decay, or its name is a lie.
    #[test]
    fn struck_presets_decay_to_silence() {
        for preset in [Preset::Bell, Preset::Chime, Preset::Pluck, Preset::Thump] {
            let envelope = preset.envelope();
            let curve = preset.curve();
            assert_eq!(
                curve,
                Curve::Exponential,
                "{} should fall exponentially",
                preset.slug()
            );
            // Late in a long render the envelope has to be nearly gone.
            let late = envelope.at(0.9, 1.0, curve);
            assert!(
                late < 0.05,
                "{} is still at {late:.3} near the end",
                preset.slug()
            );
            // And it must be loud early: a hit starts fast.
            let early = envelope.at(0.01, 1.0, curve);
            assert!(early > 0.5, "{} never gets loud: {early:.3}", preset.slug());
        }
    }

    /// Sustained presets must hold their level rather than fading away.
    #[test]
    fn sustained_presets_stay_loud_in_the_middle() {
        for preset in [Preset::Organ, Preset::Sweep, Preset::Rain, Preset::Sub] {
            let envelope = preset.envelope();
            let curve = preset.curve();
            let middle = envelope.at(0.5, 1.0, curve);
            assert!(
                middle > 0.9,
                "{} fades in the middle: {middle:.3}",
                preset.slug()
            );
        }
    }

    /// Every preset's envelope has to be usable on a short render without
    /// producing silence.
    #[test]
    fn every_preset_envelope_is_sane_on_a_short_render() {
        for preset in PRESETS {
            let envelope = preset.envelope();
            assert!(envelope.attack >= 0.0);
            assert!(envelope.decay >= 0.0);
            assert!(envelope.release >= 0.0);
            assert!((0.0..=1.0).contains(&envelope.sustain));
            // The very end is always inaudible, whatever the legs say. An
            // exponential release floors at LOG_FLOOR (-80dB) rather than exact
            // zero, which is what keeps `ln(0)` out of the math.
            let end = envelope.at(1.0, 1.0, preset.curve());
            assert!(
                end < 0.001,
                "{} ends at {end:.5}, which is still audible",
                preset.slug()
            );
        }
    }
}
