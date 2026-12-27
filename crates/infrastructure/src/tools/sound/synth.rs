//! Additive synthesis: summing sine waves into a waveform.
//!
//! Everything here is a stack of *partials* — sine waves at chosen frequencies,
//! amplitudes and phases — shaped by an envelope. Square, saw and triangle are
//! not special cases in this module: they are the harmonic series with the
//! amplitudes and signs Fourier says they need, so a square wave is just nine
//! sines agreeing with each other. That is the whole idea of the tool.
//!
//! Deterministic by construction: noise comes from a fixed-seed LCG rather than
//! the system RNG, so the same call renders the same bytes twice.

/// Sample rate used when the caller does not name one.
pub const DEFAULT_SAMPLE_RATE: u32 = 44_100;
/// Below this the harmonics of a low note stop fitting in the spectrum.
pub const MIN_SAMPLE_RATE: u32 = 4_000;
/// Above this we are spending CPU for frequencies nobody hears.
pub const MAX_SAMPLE_RATE: u32 = 192_000;
pub const MIN_DURATION_SECS: f64 = 0.005;
pub const MAX_DURATION_SECS: f64 = 60.0;
/// Ceiling on partials per voice — enough for a bright organ stop, low enough
/// that a typo'd loop cannot allocate forever.
pub const MAX_PARTIALS: usize = 96;
/// Harmonics are stopped below 90% of Nyquist: the last audible partial before
/// aliasing folds a harmonic back down as a dissonant inharmonic tone.
const NYQUIST_GUARD: f64 = 0.9;

const TWO_PI: f64 = std::f64::consts::TAU;

/// One sine wave in the stack.
#[derive(Debug, Clone, PartialEq)]
pub struct Partial {
    /// Start frequency in Hz.
    pub freq: f64,
    /// Amplitude, added un-normalized (the render is peak-normalized later).
    pub amp: f64,
    /// Start phase in radians.
    pub phase: f64,
    /// End frequency for a glide; `None` holds `freq` constant.
    pub glide_to: Option<f64>,
}

impl Partial {
    /// A constant-pitch sine.
    pub fn new(freq: f64, amp: f64) -> Self {
        Self {
            freq,
            amp,
            phase: 0.0,
            glide_to: None,
        }
    }
}

/// White noise mixed into a voice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoiseSpec {
    /// Noise level relative to the partial amplitudes.
    pub amount: f64,
    /// One-pole lowpass position in 0..1, where 1 is fully bright.
    pub lowpass: f64,
    /// Seed, so a render is reproducible.
    pub seed: u64,
}

/// A voice: its partials plus optional noise.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Voice {
    pub partials: Vec<Partial>,
    pub noise: Option<NoiseSpec>,
}

impl Voice {
    pub fn is_empty(&self) -> bool {
        self.partials.is_empty() && self.noise.is_none()
    }

    /// Total partial count, for the receipt and the ceiling check.
    pub fn partial_count(&self) -> usize {
        self.partials.len()
    }
}

/// Amplitude envelope: attack ramp, decay to `sustain`, hold, release to zero.
///
/// The sustain leg always stretches to fill `duration - release`, so a 1s tone
/// with a 10ms attack is a 1s tone and not 10ms of sound followed by silence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Envelope {
    pub attack: f64,
    pub decay: f64,
    pub sustain: f64,
    pub release: f64,
}

impl Default for Envelope {
    fn default() -> Self {
        Self {
            attack: 0.01,
            decay: 0.0,
            sustain: 1.0,
            release: 0.05,
        }
    }
}

/// How a ramp travels between its endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Curve {
    /// Straight line — the default, and what a linear fade actually sounds like.
    #[default]
    Linear,
    /// Log-space interpolation: fast first, slow tail. This is what makes a
    /// bell or a drum hit sound like a struck object instead of a fader.
    Exponential,
}

impl Curve {
    pub fn parse(name: &str) -> anyhow::Result<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "linear" | "lin" => Ok(Self::Linear),
            "exp" | "exponential" => Ok(Self::Exponential),
            other => anyhow::bail!("unknown curve '{other}'. Use 'linear' or 'exp' (exponential)."),
        }
    }
}

/// Floor for log-space ramps: -80dB is inaudible, and `ln(0)` is not a number.
const LOG_FLOOR: f64 = 1e-4;

impl Envelope {
    /// Amplitude at `t` seconds into a render of `duration` seconds.
    pub fn at(&self, t: f64, duration: f64, curve: Curve) -> f64 {
        let (attack, decay, release) = fit_legs(self.attack, self.decay, self.release, duration);
        let sustain = self.sustain.clamp(0.0, 1.0);
        let sustain_end = (duration - release).max(0.0);
        let decay_end = (attack + decay).min(sustain_end);

        if t < attack {
            ramp(0.0, 1.0, t / attack, curve)
        } else if t <= decay_end {
            let span = (decay_end - attack).max(f64::EPSILON);
            ramp(1.0, sustain, (t - attack) / span, curve)
        } else if t <= sustain_end {
            sustain
        } else if t <= duration {
            let span = (duration - sustain_end).max(f64::EPSILON);
            ramp(sustain, 0.0, (t - sustain_end) / span, curve)
        } else {
            0.0
        }
    }
}

/// Shrink the fixed legs (attack/decay/release) proportionally when they do not
/// fit inside `duration`, so a 0.05s render still gets a full envelope shape.
fn fit_legs(attack: f64, decay: f64, release: f64, duration: f64) -> (f64, f64, f64) {
    let total = attack + decay + release;
    if total <= 0.0 || total <= duration {
        return (attack.max(0.0), decay.max(0.0), release.max(0.0));
    }
    let scale = duration / total;
    (attack * scale, decay * scale, release * scale)
}

/// Interpolate `from -> to` at `x` in 0..1 along `curve`.
fn ramp(from: f64, to: f64, x: f64, curve: Curve) -> f64 {
    let x = x.clamp(0.0, 1.0);
    match curve {
        Curve::Linear => from + (to - from) * x,
        Curve::Exponential => {
            let start = from.max(LOG_FLOOR);
            let end = to.max(LOG_FLOOR);
            start * (end / start).powf(x)
        }
    }
}

/// Classic harmonic-series shapes, built out of sines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waveform {
    Sine,
    Square,
    Saw,
    Triangle,
}

impl Waveform {
    pub fn parse(name: &str) -> anyhow::Result<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "sine" => Ok(Self::Sine),
            "square" => Ok(Self::Square),
            "saw" | "sawtooth" => Ok(Self::Saw),
            "triangle" | "tri" => Ok(Self::Triangle),
            other => {
                anyhow::bail!("unknown waveform '{other}'. Use sine, square, saw or triangle.")
            }
        }
    }

    /// The harmonic stack for `shape` on `fundamental`, band-limited to
    /// `nyquist` and capped at [`MAX_PARTIALS`].
    ///
    /// Square keeps the odd harmonics with 1/n amplitude, saw keeps all of them
    /// with 1/n, triangle keeps the odd ones with 1/n² and alternating sign.
    /// Those coefficients *are* the waveform — nothing else is synthesised.
    pub fn partials(&self, fundamental: f64, nyquist: f64) -> Vec<Partial> {
        let limit = (nyquist * NYQUIST_GUARD).max(fundamental);
        let mut out = Vec::new();
        let mut harmonic = 1usize;
        while out.len() < MAX_PARTIALS {
            let freq = fundamental * harmonic as f64;
            if freq > limit {
                break;
            }
            let amp = match self {
                Waveform::Sine if harmonic == 1 => 1.0,
                Waveform::Sine => 0.0,
                Waveform::Square if harmonic % 2 == 1 => 1.0 / harmonic as f64,
                Waveform::Square => 0.0,
                Waveform::Saw => 1.0 / harmonic as f64,
                Waveform::Triangle if harmonic % 2 == 1 => {
                    let sign = if (harmonic / 2).is_multiple_of(2) {
                        1.0
                    } else {
                        -1.0
                    };
                    sign / (harmonic * harmonic) as f64
                }
                Waveform::Triangle => 0.0,
            };
            // `!= 0` rather than `> 0`: the triangle's sign alternation lives in
            // negative amplitudes, and a `> 0` filter would quietly render it as
            // a sine instead.
            if amp.abs() > f64::EPSILON {
                out.push(Partial {
                    freq,
                    amp,
                    phase: 0.0,
                    glide_to: None,
                });
            }
            harmonic += 1;
        }
        if out.is_empty() {
            // A fundamental already above Nyquist: fall back to the bare tone
            // rather than returning a voice that renders silence.
            out.push(Partial::new(fundamental, 1.0));
        }
        out
    }
}

/// Deterministic xorshift-ish LCG (Knuth multipliers) — no `rand` dependency,
/// and the same seed always renders the same noise.
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        // A zero state is a fixed point for an LCG, so nudge it awake.
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_f64(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // Top 53 bits as a float in -1..1.
        ((self.0 >> 11) as f64 / ((1u64 << 53) as f64)) - 1.0
    }
}

/// Render `voice` into mono samples in roughly -1..1 (pre-normalization).
///
/// Phase is accumulated per sample rather than computed as `sin(2π f t)`, which
/// is what makes a glide continuous: the pitch can move without the waveform
/// jumping phase at every frequency change.
pub fn render(
    voice: &Voice,
    duration: f64,
    sample_rate: u32,
    envelope: &Envelope,
    curve: Curve,
) -> Vec<f64> {
    let sr = sample_rate as f64;
    let frames = ((duration * sr).round() as usize).max(1);
    let mut samples = vec![0.0f64; frames];
    let mut phases: Vec<f64> = voice.partials.iter().map(|p| p.phase % TWO_PI).collect();
    let mut lcg = Lcg::new(voice.noise.map(|n| n.seed).unwrap_or(1));
    let mut lowpass_state = 0.0;
    let alpha = voice
        .noise
        .map(|n| n.lowpass.clamp(0.02, 1.0))
        .unwrap_or(1.0);
    let glide_span = (frames as f64 - 1.0).max(1.0);

    for (i, slot) in samples.iter_mut().enumerate() {
        let progress = i as f64 / glide_span;
        let mut sum = 0.0;
        for (j, partial) in voice.partials.iter().enumerate() {
            let freq = match partial.glide_to {
                Some(target) => partial.freq + (target - partial.freq) * progress,
                None => partial.freq,
            };
            // Wrap every step: over 60s an unwrapped phase loses float precision
            // and the top partials turn into hiss.
            phases[j] = (phases[j] + TWO_PI * freq / sr) % TWO_PI;
            sum += partial.amp * phases[j].sin();
        }
        if let Some(noise) = &voice.noise {
            lowpass_state += alpha * (lcg.next_f64() - lowpass_state);
            sum += noise.amount * lowpass_state;
        }
        *slot = sum * envelope.at(i as f64 / sr, duration, curve);
    }
    samples
}

/// Scale samples so the loudest sample hits `peak`; returns the gain applied.
pub fn normalize(samples: &mut [f64], peak: f64) -> f64 {
    let loudest = samples
        .iter()
        .fold(0.0f64, |acc, value| acc.max(value.abs()));
    if !loudest.is_infinite() && loudest <= f64::EPSILON {
        return 0.0;
    }
    let gain = peak / loudest;
    for sample in samples.iter_mut() {
        *sample *= gain;
    }
    gain
}

/// Root-mean-square loudness of the render — reported so the caller can tell a
/// quiet pad from a full-scale drone without opening the file.
pub fn rms(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let energy = samples.iter().map(|s| s * s).sum::<f64>();
    (energy / samples.len() as f64).sqrt()
}

/// Validate a duration, with a remedy that names the range.
pub fn check_duration(duration: f64) -> anyhow::Result<f64> {
    anyhow::ensure!(
        duration.is_finite() && (MIN_DURATION_SECS..=MAX_DURATION_SECS).contains(&duration),
        "duration {duration} is out of range — pass seconds between {MIN_DURATION_SECS} and {MAX_DURATION_SECS}"
    );
    Ok(duration)
}

/// Validate a sample rate, with a remedy that names the range.
pub fn check_sample_rate(rate: u32) -> anyhow::Result<u32> {
    anyhow::ensure!(
        (MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&rate),
        "sample_rate {rate} is out of range — pass a rate between {MIN_SAMPLE_RATE} and {MAX_SAMPLE_RATE} Hz (44100 is CD quality)"
    );
    Ok(rate)
}

/// Validate a frequency the caller supplied directly.
pub fn check_freq(freq: f64) -> anyhow::Result<f64> {
    anyhow::ensure!(
        freq.is_finite() && freq > 0.0,
        "frequency {freq} is invalid — pass a positive number of Hz"
    );
    Ok(freq)
}

/// Validate a partial count against [`MAX_PARTIALS`], with a remedy.
pub fn check_partial_count(count: usize) -> anyhow::Result<usize> {
    anyhow::ensure!(
        count <= MAX_PARTIALS,
        "{count} partials is too many — the ceiling is {MAX_PARTIALS} per voice"
    );
    Ok(count)
}

/// Fail loudly when a voice would render silence, instead of writing a file
/// that plays nothing and leaves the caller guessing.
pub fn require_sound(voice: &Voice) -> anyhow::Result<()> {
    anyhow::ensure!(
        !voice.is_empty(),
        "the sound has nothing in it — pass `partials`, a `wave`, `noise`, or a `preset`"
    );
    Ok(())
}

/// Human-readable summary of a voice, for the tool receipt.
pub fn describe(voice: &Voice) -> String {
    let mut parts: Vec<String> = voice
        .partials
        .iter()
        .map(|p| match p.glide_to {
            Some(target) => format!("{:.1}->{:.1}Hz@{:.2}", p.freq, target, p.amp),
            None => format!("{:.1}Hz@{:.2}", p.freq, p.amp),
        })
        .collect();
    if let Some(noise) = &voice.noise {
        parts.push(format!(
            "noise@{:.2}(lp {:.2})",
            noise.amount, noise.lowpass
        ));
    }
    parts.join(" + ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A single sine voice: the simplest stack there is.
    fn sine_voice(freq: f64, amp: f64) -> Voice {
        Voice {
            partials: vec![Partial::new(freq, amp)],
            noise: None,
        }
    }

    /// A pure sine at exactly one period must come back as one period: this is
    /// the whole premise of the tool, so it gets the first test.
    #[test]
    fn a_single_sine_renders_its_frequency() {
        let sr = 1000;
        // A flat envelope (no attack/release) so the peak is the sine's own.
        let flat = Envelope {
            attack: 0.0,
            decay: 0.0,
            sustain: 1.0,
            release: 0.0,
        };
        // Two cycles at 100Hz over 20ms, so the period can be checked directly.
        let samples = render(&sine_voice(100.0, 1.0), 0.02, sr, &flat, Curve::Linear);
        // 100Hz at 1kHz repeats every 10 samples: the second cycle must match
        // the first sample for sample.
        let period = 10;
        for (index, value) in samples.iter().enumerate().skip(period) {
            assert!(
                (value - samples[index - period]).abs() < 1e-12,
                "sample {index} broke the period"
            );
        }
        // Peak amplitude is 1.0 somewhere in the tone.
        let loudest = samples.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((loudest - 1.0).abs() < 0.05, "loudest: {loudest}");
    }

    /// Two sines an octave apart must not cancel into silence.
    #[test]
    fn colliding_partials_sum_instead_of_cancelling() {
        let voice = Voice {
            partials: vec![Partial::new(220.0, 0.5), Partial::new(440.0, 0.5)],
            noise: None,
        };
        let samples = render(&voice, 0.05, 8_000, &Envelope::default(), Curve::Linear);
        let loudest = samples.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(loudest > 0.5, "two sines must add up, got {loudest}");
    }

    /// The square wave is odd harmonics with 1/n amplitude — asserted directly,
    /// because that claim is the module's whole justification.
    #[test]
    fn a_square_wave_keeps_odd_harmonics_with_inverse_amplitude() {
        let partials = Waveform::Square.partials(100.0, 8_000.0);
        assert_eq!(partials[0].freq, 100.0);
        assert!((partials[0].amp - 1.0).abs() < 1e-12);
        // Next partial is the 3rd harmonic at 1/3, never the 2nd.
        assert!((partials[1].freq - 300.0).abs() < 1e-9);
        assert!((partials[1].amp - 1.0 / 3.0).abs() < 1e-12);
        assert!(partials.iter().all(|p| (p.freq / 100.0) % 2.0 == 1.0));
    }

    /// A saw keeps every harmonic; a triangle alternates sign on the odd ones.
    #[test]
    fn saw_keeps_every_harmonic_and_triangle_alternates() {
        let saw = Waveform::Saw.partials(100.0, 2_000.0);
        // Nyquist guard is 0.9, so harmonics stop at 1800Hz: 18 partials.
        assert_eq!(saw.len(), 18, "100..1800Hz in 1/n steps");
        assert!((saw[3].freq - 400.0).abs() < 1e-9);

        let tri = Waveform::Triangle.partials(100.0, 2_000.0);
        assert!(tri.iter().all(|p| (p.freq / 100.0) % 2.0 == 1.0));
        assert!(
            tri.iter().any(|p| p.amp < 0.0),
            "triangle needs negative partials"
        );
    }

    /// Band-limiting: nothing may be placed above the Nyquist guard.
    #[test]
    fn harmonics_stop_below_nyquist() {
        let partials = Waveform::Saw.partials(1_000.0, 4_000.0);
        assert!(
            partials.iter().all(|p| p.freq <= 4_000.0 * NYQUIST_GUARD),
            "aliased harmonic escaped: {partials:?}"
        );
    }

    /// A fundamental above Nyquist still has to produce sound, not silence.
    #[test]
    fn an_unrepresentable_fundamental_falls_back_to_the_bare_tone() {
        let partials = Waveform::Saw.partials(5_000.0, 4_000.0);
        assert_eq!(partials.len(), 1);
        assert!((partials[0].freq - 5_000.0).abs() < 1e-9);
    }

    /// The default envelope fills the render: no silent tail.
    #[test]
    fn the_default_envelope_covers_the_whole_duration() {
        let envelope = Envelope::default();
        assert!(envelope.at(0.5, 1.0, Curve::Linear) > 0.99);
        assert!(envelope.at(0.0, 1.0, Curve::Linear) < 0.02, "soft attack");
        assert!(envelope.at(1.0, 1.0, Curve::Linear) < 0.02, "soft release");
        // Past the end there is nothing left.
        assert_eq!(envelope.at(2.0, 1.0, Curve::Linear), 0.0);
    }

    /// Legs that do not fit are shrunk rather than overlapping the release.
    #[test]
    fn over_long_envelope_legs_are_scaled_to_fit() {
        let envelope = Envelope {
            attack: 1.0,
            decay: 1.0,
            sustain: 1.0,
            release: 1.0,
        };
        // At t=0.1s the scaled release is mid-way (legs shrank to fit 0.1s).
        let value = envelope.at(0.08, 0.1, Curve::Linear);
        assert!(value > 0.0 && value < 1.0, "scaled ramp, got {value}");
    }

    /// Exponential ramps fall fast and land low — the bell shape.
    #[test]
    fn an_exponential_release_falls_faster_than_a_linear_one() {
        let envelope = Envelope {
            attack: 0.0,
            decay: 0.0,
            sustain: 1.0,
            release: 1.0,
        };
        let exp = envelope.at(0.25, 1.0, Curve::Exponential);
        let lin = envelope.at(0.25, 1.0, Curve::Linear);
        assert!(exp < lin, "exp {exp} must fall below lin {lin}");
        assert!(exp > 0.0, "the floor keeps it audible");
    }

    /// A glide must move the pitch continuously: the zero crossings of the first
    /// half are close together at the start and far apart at the end.
    #[test]
    fn a_glide_sweeps_upwards() {
        let voice = Voice {
            partials: vec![Partial {
                freq: 200.0,
                amp: 1.0,
                phase: 0.0,
                glide_to: Some(1_000.0),
            }],
            noise: None,
        };
        let sr = 8_000;
        let samples = render(&voice, 0.2, sr, &Envelope::default(), Curve::Linear);
        let crossings = |window: &[f64]| {
            window
                .windows(2)
                .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
                .count()
        };
        let quarter = samples.len() / 4;
        let early = crossings(&samples[..quarter]);
        let late = crossings(&samples[3 * quarter..]);
        assert!(early > 0 && late > early, "early {early} late {late}");
    }

    /// Same seed, same bytes: renders have to be reproducible.
    #[test]
    fn noise_is_deterministic_for_a_seed() {
        let voice = || Voice {
            partials: Vec::new(),
            noise: Some(NoiseSpec {
                amount: 1.0,
                lowpass: 1.0,
                seed: 42,
            }),
        };
        let a = render(&voice(), 0.01, 8_000, &Envelope::default(), Curve::Linear);
        let b = render(&voice(), 0.01, 8_000, &Envelope::default(), Curve::Linear);
        assert_eq!(a, b);
    }

    /// A zero seed must not produce a stuck-at-zero LCG.
    #[test]
    fn a_zero_seed_still_produces_noise() {
        let voice = Voice {
            partials: Vec::new(),
            noise: Some(NoiseSpec {
                amount: 1.0,
                lowpass: 1.0,
                seed: 0,
            }),
        };
        let samples = render(&voice, 0.01, 8_000, &Envelope::default(), Curve::Linear);
        assert!(samples.iter().any(|s| s.abs() > 0.1));
    }

    #[test]
    fn normalize_puts_the_peak_on_target() {
        let mut samples = vec![0.0, 0.25, -0.5, 0.1];
        let gain = normalize(&mut samples, 0.8);
        assert!((gain - 1.6).abs() < 1e-12);
        let loudest = samples.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((loudest - 0.8).abs() < 1e-12);
    }

    /// Silence must not divide by zero into NaN.
    #[test]
    fn normalizing_silence_reports_zero_gain() {
        let mut samples = vec![0.0; 8];
        assert_eq!(normalize(&mut samples, 0.9), 0.0);
        assert!(samples.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn rms_of_a_full_scale_sine_is_about_half() {
        let flat = Envelope {
            attack: 0.0,
            decay: 0.0,
            sustain: 1.0,
            release: 0.0,
        };
        let voice = sine_voice(100.0, 1.0);
        let samples = render(&voice, 0.1, 8_000, &flat, Curve::Linear);
        let value = rms(&samples);
        assert!((value - 0.707).abs() < 0.02, "rms {value}");
    }

    #[test]
    fn validation_reports_the_range_it_wanted() {
        let err = check_duration(0.0).unwrap_err().to_string();
        assert!(err.contains("0.005"), "{err}");
        let err = check_sample_rate(10).unwrap_err().to_string();
        assert!(err.contains("44100"), "{err}");
        let err = check_freq(-5.0).unwrap_err().to_string();
        assert!(err.contains("positive"), "{err}");
        let err = check_partial_count(MAX_PARTIALS + 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&MAX_PARTIALS.to_string()), "{err}");
    }

    #[test]
    fn an_empty_voice_is_refused_with_a_remedy() {
        let err = require_sound(&Voice::default()).unwrap_err().to_string();
        assert!(err.contains("preset"), "{err}");
    }

    #[test]
    fn curve_and_waveform_parsing_names_the_alternatives() {
        assert_eq!(Curve::parse("EXP").unwrap(), Curve::Exponential);
        let err = Curve::parse("wobbly").unwrap_err().to_string();
        assert!(err.contains("linear"), "{err}");
        assert_eq!(Waveform::parse("Sawtooth").unwrap(), Waveform::Saw);
        let err = Waveform::parse("banjo").unwrap_err().to_string();
        assert!(err.contains("sine"), "{err}");
    }

    #[test]
    fn a_voice_describes_itself_for_the_receipt() {
        let voice = Voice {
            partials: vec![
                Partial::new(440.0, 0.5),
                Partial {
                    freq: 200.0,
                    amp: 1.0,
                    phase: 0.0,
                    glide_to: Some(600.0),
                },
            ],
            noise: Some(NoiseSpec {
                amount: 0.2,
                lowpass: 0.5,
                seed: 1,
            }),
        };
        let text = describe(&voice);
        assert!(text.contains("440.0Hz"), "{text}");
        assert!(text.contains("200.0->600.0Hz"), "{text}");
        assert!(text.contains("noise"), "{text}");
    }
}
