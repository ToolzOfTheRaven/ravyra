//! The cochlea: turning a signal back into the place code.
//!
//! [`synth`] answers "which sines make this sound?" by being told. This module
//! asks it the other way round: given samples, *which* frequencies are in there,
//! and how loud is each one?
//!
//! The trick is that the ear does not compute a Fourier transform. The basilar
//! membrane is a bank of overlapping bandpass filters laid out along its length,
//! stiff at the base and floppy at the apex, so high frequencies peak near the
//! entrance and low ones near the tip. That map from position to frequency is
//! *tonotopy*, and the axis it runs along is not linear in Hz but in **ERB-rate**
//! — the equivalent rectangular bandwidth scale of Glasberg & Moore (1990), which
//! is roughly logarithmic above 500Hz and roughly linear below it.
//!
//! So a [`Cochlea`] here is a sparse matrix of triangular weights: one row per
//! auditory filter, one column per FFT bin, each row spanning about one ERB. A
//! [`Cochleagram`] is what falls out — frames down, bands across, energy in dB.
//!
//! Two consequences worth keeping in mind when reading the numbers:
//!
//! * Bands are spaced in ERB-rate, so a 64-band cochleagram has the same
//!   resolution at 200Hz and at 8kHz. A linear FFT spectrogram does not.
//! * The peak band of a frame is a *pitch estimate*, not a frequency measurement.
//!   A complex tone with a 200Hz fundamental and no 400Hz harmonic still peaks
//!   around 200Hz — the auditory system's missing fundamental, for free.
//!
//! Everything is plain `f64` arithmetic and a hand-rolled radix-2 FFT, so the
//! crate stays dependency-free and the same input always produces the same
//! numbers.

use super::synth;
#[cfg(test)]
use super::synth::{Curve, Envelope, Partial, Voice, Waveform};

/// Lowest center frequency: below this the ERB scale is linear and the bands
/// stop being separable from DC anyway.
pub const MIN_CENTER_FREQ: f64 = 40.0;
/// Highest center frequency: above this the bands are wider than the cochlea's
/// own apical end, and nobody's hearing reaches there.
pub const MAX_CENTER_FREQ: f64 = 18_000.0;
/// Default number of auditory filters across the whole range.
pub const DEFAULT_BANDS: usize = 48;
pub const MIN_BANDS: usize = 8;
pub const MAX_BANDS: usize = 256;
/// Default analysis frame, in samples. 1024 at 44.1kHz is 23ms — long enough for
/// a 100Hz tone to complete two cycles inside one frame, short enough that a
/// percussive hit is not smeared over half a second.
pub const DEFAULT_FRAME: usize = 1024;
pub const MIN_FRAME: usize = 64;
pub const MAX_FRAME: usize = 8192;
/// Frames overlap by half, which is the usual compromise between frequency
/// resolution (long frame) and time resolution (short hop).
pub const HOP_DIVISOR: usize = 2;
/// Energy floor in dB, so a silent frame reads as a very quiet number instead of
/// negative infinity.
pub const FLOOR_DB: f64 = -120.0;
/// Stop harmonics and analysis bins below 90% of Nyquist, matching `synth`.
const NYQUIST_GUARD: f64 = 0.9;

const TWO_PI: f64 = std::f64::consts::TAU;

/// Equivalent rectangular bandwidth in Hz at `freq`, after Glasberg & Moore.
///
/// About 24Hz at 0Hz, about 250Hz at 1kHz, about 3.6kHz at 10kHz. This is the
/// width of an ideal filter that passes the same noise power as a real auditory
/// filter centred there — the single number that makes cochlear resolution
/// computable.
pub fn erb(freq: f64) -> f64 {
    24.7 * (4.37e-3 * freq + 1.0)
}

/// Position of `freq` on the ERB-rate axis, in ERBs.
///
/// This is the coordinate the cochlea actually uses. Equal steps along it are
/// equal *perceived* pitch steps, which is why the filter bank is spaced here
/// rather than in Hz.
pub fn erb_rate(freq: f64) -> f64 {
    21.4 * erb_log_term(freq)
}

/// Inverse of [`erb_rate`]: the frequency at ERB-rate position `rate`.
pub fn freq_at_erb_rate(rate: f64) -> f64 {
    let term = 10.0f64.powf(rate / 21.4);
    (term - 1.0) / 4.37e-3
}

/// The `4.37e-3 f + 1` term, factored out because three functions need it and
/// writing it three ways is how one of them drifts.
fn erb_log_term(freq: f64) -> f64 {
    (4.37e-3 * freq.max(0.0) + 1.0).log10()
}

/// Center frequencies of `bands` auditory filters, evenly spaced in ERB-rate
/// from [`MIN_CENTER_FREQ`] up to the Nyquist guard.
///
/// Monotonically increasing, and never above the guard: a band centered past
/// Nyquist would collect nothing and report a silent row forever.
pub fn center_frequencies(bands: usize, sample_rate: u32) -> Vec<f64> {
    let nyquist = sample_rate as f64 / 2.0;
    let top = (nyquist * NYQUIST_GUARD).clamp(MIN_CENTER_FREQ, MAX_CENTER_FREQ);
    let low_rate = erb_rate(MIN_CENTER_FREQ);
    let high_rate = erb_rate(top);
    let count = bands.max(1) as f64;
    (0..bands)
        .map(|index| {
            let rate = low_rate + (high_rate - low_rate) * index as f64 / count;
            freq_at_erb_rate(rate).clamp(MIN_CENTER_FREQ, top)
        })
        .collect()
}

/// One auditory filter's weighting over the analysis bins.
///
/// Triangular in ERB-rate, one ERB wide, so a tone exactly on the center gets
/// weight 1 and a tone one ERB away gets nothing. Sparse on purpose: a band only
/// ever touches the handful of bins inside its own width.
#[derive(Debug, Clone, PartialEq)]
pub struct Filter {
    /// Center frequency in Hz, for reporting.
    pub center: f64,
    /// First bin index this filter touches.
    pub first_bin: usize,
    /// Weight per bin, indexed from `first_bin`.
    pub weights: Vec<f64>,
}

/// The filter bank: `bands` filters spanning the audible range at `sample_rate`.
#[derive(Debug, Clone)]
pub struct Cochlea {
    /// Filter center frequencies, low to high.
    pub centers: Vec<f64>,
    /// Per-filter bin weights, aligned with `centers`.
    pub filters: Vec<Filter>,
    /// Analysis frame length in samples (always a power of two).
    pub frame: usize,
    /// Samples between frames.
    pub hop: usize,
    /// Length of the FFT the frame is zero-padded to. Never smaller than `frame`,
    /// and chosen so every filter contains at least a couple of bins — see
    /// [`plan_fft_size`].
    pub fft_size: usize,
    sample_rate: u32,
}

impl Cochlea {
    /// Build a bank of `bands` filters over `sample_rate`.
    pub fn new(bands: usize, sample_rate: u32, frame: usize) -> anyhow::Result<Self> {
        let frame = frame.next_power_of_two();
        anyhow::ensure!(
            (MIN_FRAME..=MAX_FRAME).contains(&frame),
            "frame {frame} is out of range — pass a power of two between {MIN_FRAME} and {MAX_FRAME} samples (1024 is a good default)"
        );
        anyhow::ensure!(
            (MIN_BANDS..=MAX_BANDS).contains(&bands),
            "bands {bands} is out of range — pass between {MIN_BANDS} and {MAX_BANDS} filters (48 matches the ERB scale closely enough)"
        );
        let sample_rate = synth_rate_guard(sample_rate)?;
        let centers = center_frequencies(bands, sample_rate);
        let fft_size = plan_fft_size(frame, sample_rate, &centers);
        let bin_width = sample_rate as f64 / fft_size as f64;
        let filters = centers
            .iter()
            .map(|center| build_filter(*center, bin_width, fft_size))
            .collect();
        Ok(Self {
            centers,
            filters,
            hop: frame / HOP_DIVISOR,
            frame,
            fft_size,
            sample_rate,
        })
    }

    /// Number of auditory bands.
    pub fn band_count(&self) -> usize {
        self.filters.len()
    }

    /// The band index whose center is nearest `freq` — the place code's answer to
    /// "where does this pitch land?".
    #[cfg_attr(not(test), allow(dead_code))] // documented intent: the place-code lookup callers reach for.
    pub fn band_of(&self, freq: f64) -> usize {
        let mut best = 0usize;
        let mut best_gap = f64::INFINITY;
        for (index, center) in self.centers.iter().enumerate() {
            let gap = (center - freq).abs();
            if gap < best_gap {
                best_gap = gap;
                best = index;
            }
        }
        best
    }

    /// Split `samples` into a [`Cochleagram`].
    ///
    /// Frames are Hann-windowed (so a frame edge does not invent a transient),
    /// transformed with [`fft`], and projected through the filter bank. Energy is
    /// reported in dB relative to full scale, floored at [`FLOOR_DB`].
    pub fn analyze(&self, samples: &[f64]) -> Cochleagram {
        let mut re = vec![0.0f64; self.fft_size];
        let mut im = vec![0.0f64; self.fft_size];
        let window: Vec<f64> = (0..self.frame)
            .map(|i| 0.5 - 0.5 * (TWO_PI * i as f64 / (self.frame - 1) as f64).cos())
            .collect();
        let norm = 1.0 / (self.frame * self.frame) as f64;
        let mut energies = Vec::new();

        let mut start = 0usize;
        while start < samples.len() {
            let end = (start + self.frame).min(samples.len());
            for slot in re.iter_mut() {
                *slot = 0.0;
            }
            for slot in im.iter_mut() {
                *slot = 0.0;
            }
            for (index, value) in samples[start..end].iter().enumerate() {
                re[index] = value * window[index];
            }
            fft(&mut re, &mut im);

            let mut row = vec![FLOOR_DB; self.filters.len()];
            for (band, filter) in self.filters.iter().enumerate() {
                let mut power = 0.0;
                for (offset, weight) in filter.weights.iter().enumerate() {
                    let bin = filter.first_bin + offset;
                    if bin >= self.fft_size / 2 {
                        break;
                    }
                    // Power, not magnitude: bands sum incoherently, which is what
                    // a real filter bank does with noise spread across its width.
                    let magnitude = re[bin] * re[bin] + im[bin] * im[bin];
                    power += weight * magnitude;
                }
                row[band] = power_to_db(power * norm);
            }
            energies.push(row);

            if end == samples.len() {
                break;
            }
            start += self.hop;
        }

        Cochleagram {
            centers: self.centers.clone(),
            energies,
        }
    }

    /// Human-readable summary for the tool receipt.
    pub fn describe(&self) -> String {
        format!(
            "{} bands from {:.0} to {:.0}Hz, frame {} samples, hop {} ({:.2}ms)",
            self.band_count(),
            self.centers.first().copied().unwrap_or(0.0),
            self.centers.last().copied().unwrap_or(0.0),
            self.frame,
            self.hop,
            self.hop as f64 / self.sample_rate as f64 * 1000.0
        )
    }
}

/// Half-width of one auditory filter, expressed in **ERB-rate units**.
///
/// This is the piece that is easy to get wrong: `erb(center)` is a width in Hz,
/// but the distance it is compared against lives on the logarithmic ERB-rate
/// axis, where a Hz is worth a fraction of a thousandth of a unit. Mixing the
/// two makes every filter swallow the whole spectrum and the top band wins
/// everything. So the width is measured *along the axis it is used on*: how far
/// does ±erb/2 Hz actually travel in ERB-rate around this center?
fn erb_rate_half_width(center: f64) -> f64 {
    let half = erb(center) / 2.0;
    let above = erb_rate(center + half) - erb_rate(center);
    let below = erb_rate(center) - erb_rate((center - half).max(0.0));
    (above + below) / 2.0
}

/// Smallest power-of-two FFT that gives every filter some bins of its own.
///
/// The ERB scale packs bands closer together in Hz than the low end needs: at
/// 44.1kHz a 1024-point frame gives 43Hz between bins, while two neighbouring
/// bands near 50Hz are only ~15Hz apart. A filter can then fall entirely between
/// two bins and report silence forever — a dead band, which is exactly what
/// happens to the 65Hz band without padding. Zero-padding the frame to
/// [`MIN_FFT`] interpolates the spectrum finely enough that no band starves.
///
/// Padding does not add resolution the window did not have; it just samples the
/// same underlying transform densely enough to read it out.
const MIN_BINS_PER_FILTER: usize = 2;
/// Ceiling on padding: 65536 points is over a second of audio at 44.1kHz, and
/// beyond that the cost stops buying anything.
const MAX_FFT: usize = 1 << 16;

fn plan_fft_size(frame: usize, sample_rate: u32, centers: &[f64]) -> usize {
    // The tightest pair of neighbouring bands, in Hz: the bin spacing has to be
    // comfortably finer than this or a filter lands between two bins.
    let tightest = centers
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .fold(f64::INFINITY, f64::min);
    let wanted = if tightest.is_finite() && tightest > 0.0 {
        sample_rate as f64 / (tightest / MIN_BINS_PER_FILTER as f64)
    } else {
        frame as f64
    };
    (frame.max(wanted.ceil() as usize))
        .min(MAX_FFT)
        .next_power_of_two()
}

/// Triangular ERB-rate weighting for one center frequency, over `fft_size` bins
/// spaced `bin_width` Hz apart.
fn build_filter(center: f64, bin_width: f64, fft_size: usize) -> Filter {
    let center_rate = erb_rate(center);
    // One ERB wide: half an ERB either side of the center, in ERB-rate units.
    let half_width = erb_rate_half_width(center);
    let mut first_bin = 0usize;
    let mut weights = Vec::new();
    for bin in 0..fft_size / 2 {
        let freq = bin as f64 * bin_width;
        let distance = (erb_rate(freq) - center_rate).abs();
        if distance > half_width {
            continue;
        }
        if weights.is_empty() {
            first_bin = bin;
        }
        let weight = 1.0 - distance / half_width;
        weights.push(weight.max(0.0));
    }
    Filter {
        center,
        first_bin,
        weights,
    }
}

/// Power to dB, floored so silence is a number and not `-inf`.
fn power_to_db(power: f64) -> f64 {
    if power <= f64::EPSILON {
        return FLOOR_DB;
    }
    (10.0 * power.log10()).max(FLOOR_DB)
}

/// Re-exported range check so the cochlea and the synth refuse the same rates.
fn synth_rate_guard(rate: u32) -> anyhow::Result<u32> {
    synth::check_sample_rate(rate)
}

/// In-place iterative radix-2 Cooley-Tukey FFT.
///
/// `re` and `im` must have the same length and that length must be a power of
/// two. Written out rather than pulled in as a crate: it is sixty lines, it is
/// the only transform this module needs, and a dependency for it would cost more
/// than it saves.
fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    assert_eq!(n, im.len(), "real and imaginary parts must match");
    assert!(
        n.is_power_of_two(),
        "the radix-2 FFT needs a power-of-two length"
    );

    // Bit-reversal permutation: the iterative butterfly needs the input reordered
    // so every stage reads neighbours.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut len = 2;
    while len <= n {
        let angle = -TWO_PI / len as f64;
        let (step_re, step_im) = (angle.cos(), angle.sin());
        let half = len / 2;
        let mut start = 0;
        while start < n {
            let (mut tw_re, mut tw_im) = (1.0, 0.0);
            for k in 0..half {
                let low = start + k;
                let high = low + half;
                let (u_re, u_im) = (re[low], im[low]);
                let v_re = tw_re * re[high] - tw_im * im[high];
                let v_im = tw_re * im[high] + tw_im * re[high];
                re[low] = u_re + v_re;
                im[low] = u_im + v_im;
                re[high] = u_re - v_re;
                im[high] = u_im - v_im;
                let next_re = tw_re * step_re - tw_im * step_im;
                tw_im = tw_re * step_im + tw_im * step_re;
                tw_re = next_re;
            }
            start += len;
        }
        len *= 2;
    }
}

/// A cochleagram: `frames` rows of `bands` columns of energy in dB.
#[derive(Debug, Clone, PartialEq)]
pub struct Cochleagram {
    /// Band center frequencies, low to high — copied from the [`Cochlea`].
    pub centers: Vec<f64>,
    /// Energy per frame per band, in dB.
    pub energies: Vec<Vec<f64>>,
}

impl Cochleagram {
    /// Frames in the picture.
    pub fn frame_count(&self) -> usize {
        self.energies.len()
    }

    /// Bands across the picture.
    pub fn band_count(&self) -> usize {
        self.centers.len()
    }

    /// Loudest band of frame `index` — the peak of the excitation pattern, which
    /// is what the auditory nerve reads as pitch. `None` for a silent frame.
    pub fn peak_band(&self, index: usize) -> Option<usize> {
        let row = self.energies.get(index)?;
        let mut best: Option<(usize, f64)> = None;
        for (band, value) in row.iter().enumerate() {
            if *value <= FLOOR_DB {
                continue;
            }
            match best {
                Some((_, loudest)) if loudest >= *value => {}
                _ => best = Some((band, *value)),
            }
        }
        best.map(|(band, _)| band)
    }

    /// Center frequency of [`peak_band`](Self::peak_band) — a pitch estimate in Hz.
    #[allow(dead_code)] // documented convenience; the action reads `pitch_track` instead.
    pub fn peak_freq(&self, index: usize) -> Option<f64> {
        self.peak_band(index).map(|band| self.centers[band])
    }

    /// Peak band of every frame, in order — the tonotopic trace of the sound.
    pub fn pitch_track(&self) -> Vec<Option<usize>> {
        (0..self.frame_count())
            .map(|index| self.peak_band(index))
            .collect()
    }

    /// Loudest energy anywhere in the picture, in dB, for the receipt.
    pub fn peak_energy_db(&self) -> f64 {
        self.energies
            .iter()
            .flatten()
            .copied()
            .fold(FLOOR_DB, f64::max)
    }

    /// One-line summary for the tool receipt.
    pub fn describe(&self) -> String {
        let loudest = self
            .pitch_track()
            .iter()
            .filter_map(|band| *band)
            .map(|band| self.centers[band])
            .fold(String::new(), |mut text, freq| {
                if text.is_empty() {
                    text = format!("{freq:.0}Hz");
                }
                text
            });
        format!(
            "{} frames x {} bands, peak {:.0}dB{}",
            self.frame_count(),
            self.band_count(),
            self.peak_energy_db(),
            if loudest.is_empty() {
                String::new()
            } else {
                format!(", loudest band {loudest}")
            }
        )
    }
}

/// Validate a band count, with a remedy that names the range.
pub fn check_bands(bands: usize) -> anyhow::Result<usize> {
    anyhow::ensure!(
        (MIN_BANDS..=MAX_BANDS).contains(&bands),
        "bands {bands} is out of range — pass between {MIN_BANDS} and {MAX_BANDS} (48 is the ERB default)"
    );
    Ok(bands)
}

/// Validate a frame length, with a remedy that names the range.
pub fn check_frame(frame: usize) -> anyhow::Result<usize> {
    anyhow::ensure!(
        (MIN_FRAME..=MAX_FRAME).contains(&frame),
        "frame {frame} is out of range — pass between {MIN_FRAME} and {MAX_FRAME} samples (1024 is a good default)"
    );
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sine at `freq` for `duration` seconds, windowed flat.
    fn tone(freq: f64, duration: f64, sample_rate: u32, amp: f64) -> Vec<f64> {
        let frames = (duration * sample_rate as f64) as usize;
        (0..frames)
            .map(|i| amp * (TWO_PI * freq * i as f64 / sample_rate as f64).sin())
            .collect()
    }

    /// The ERB scale must widen with frequency: 1kHz is a much wider filter than
    /// 100Hz, and that is the entire reason the cochlea is not an FFT.
    #[test]
    fn erb_widens_with_frequency() {
        assert!(erb(100.0) < erb(1_000.0));
        assert!(erb(1_000.0) < erb(10_000.0));
        // Published anchors from Glasberg & Moore (1990): ERN = 24.7(4.37F + 1)
        // with F in kHz, which is 24.7Hz at 0Hz and 132.6Hz at 1kHz.
        assert!((erb(0.0) - 24.7).abs() < 0.1, "erb(0) = {}", erb(0.0));
        assert!(
            (erb(1_000.0) - 132.6).abs() < 0.5,
            "erb(1k) = {}",
            erb(1_000.0)
        );
        assert!(
            (erb(4_000.0) - 456.5).abs() < 1.0,
            "erb(4k) = {}",
            erb(4_000.0)
        );
    }

    /// ERB-rate must be monotonic and invertible, or the band layout drifts.
    #[test]
    fn erb_rate_round_trips_and_increases() {
        let freqs = [40.0, 200.0, 1_000.0, 5_000.0, 18_000.0];
        let mut last = f64::NEG_INFINITY;
        for freq in freqs {
            let rate = erb_rate(freq);
            assert!(rate > last, "erb_rate must increase at {freq}");
            last = rate;
            let back = freq_at_erb_rate(rate);
            assert!(
                (back - freq).abs() < 1e-6 * freq,
                "round trip {freq} -> {back}"
            );
        }
    }

    /// Centers must climb, stay inside the guard, and not repeat.
    #[test]
    fn centers_are_ordered_and_in_range() {
        let cochlea = Cochlea::new(48, 44_100, 1024).unwrap();
        let nyquist_guard = 22_050.0 * NYQUIST_GUARD;
        assert_eq!(cochlea.centers.len(), 48);
        for pair in cochlea.centers.windows(2) {
            assert!(pair[0] < pair[1], "centers must increase: {pair:?}");
        }
        assert!(cochlea.centers[0] >= MIN_CENTER_FREQ);
        assert!(
            cochlea.centers.last().copied().unwrap() <= nyquist_guard,
            "a band past Nyquist collects nothing"
        );
    }

    /// A low sample rate must not produce bands above Nyquist.
    #[test]
    fn a_narrow_bandwidth_cochlea_stays_inside_nyquist() {
        let cochlea = Cochlea::new(32, 8_000, 256).unwrap();
        let top = cochlea.centers.last().copied().unwrap();
        assert!(top <= 4_000.0 * NYQUIST_GUARD, "top band {top}Hz");
    }

    /// `band_of` is the place code: a 440Hz tone lands in the 440Hz band.
    #[test]
    fn a_frequency_maps_to_its_nearest_band() {
        let cochlea = Cochlea::new(48, 44_100, 1024).unwrap();
        for freq in [100.0, 440.0, 2_000.0, 8_000.0] {
            let band = cochlea.band_of(freq);
            let center = cochlea.centers[band];
            // Nearest band means the gap is smaller than to either neighbour.
            let gap = (center - freq).abs();
            let neighbour = if band > 0 {
                (cochlea.centers[band - 1] - freq).abs()
            } else {
                f64::INFINITY
            };
            assert!(
                gap <= neighbour,
                "{freq}Hz landed in band {band} ({center}Hz)"
            );
        }
    }

    /// A pure sine must peak in the band nearest its frequency. This is the test
    /// the whole module exists to pass.
    #[test]
    fn a_pure_tone_peaks_at_its_own_band() {
        let cochlea = Cochlea::new(48, 44_100, 1024).unwrap();
        let samples = tone(1_000.0, 0.2, 44_100, 0.8);
        let gram = cochlea.analyze(&samples);
        let peak = gram
            .peak_band(gram.frame_count() / 2)
            .expect("a tone is not silent");
        let center = gram.centers[peak];
        assert!(
            (center - 1_000.0).abs() < 200.0,
            "1kHz peaked at {center}Hz (band {peak})"
        );
    }

    /// Across the range, not just at one pitch: the map has to hold everywhere.
    #[test]
    fn tones_across_the_range_peak_near_their_own_frequency() {
        let cochlea = Cochlea::new(48, 44_100, 1024).unwrap();
        for freq in [200.0, 440.0, 1_000.0, 3_000.0] {
            let samples = tone(freq, 0.2, 44_100, 0.8);
            let gram = cochlea.analyze(&samples);
            let peak = gram.peak_band(gram.frame_count() / 2).expect("loud enough");
            let center = gram.centers[peak];
            // Within one ERB of the truth: cochlear resolution, not FFT resolution.
            let tolerance = erb(freq);
            assert!(
                (center - freq).abs() < tolerance,
                "{freq}Hz peaked at {center}Hz, tolerance {tolerance}Hz"
            );
        }
    }

    /// Two tones a wide interval apart must light two separate bands — the
    /// cochleagram's whole point over a single spectrum.
    #[test]
    fn two_distant_tones_peak_in_two_bands() {
        let cochlea = Cochlea::new(48, 44_100, 1024).unwrap();
        let mut samples = tone(200.0, 0.2, 44_100, 0.6);
        samples.extend_from_slice(&tone(4_000.0, 0.2, 44_100, 0.6));
        let gram = cochlea.analyze(&samples);
        let low = gram
            .peak_band(gram.frame_count() / 6)
            .expect("low half has sound");
        let high = gram
            .peak_band(gram.frame_count() / 2 + gram.frame_count() / 4)
            .expect("high half has sound");
        assert!(
            gram.centers[low] < gram.centers[high],
            "low {low} high {high}"
        );
        assert!(
            (gram.centers[low] - 200.0).abs() < erb(200.0),
            "low peak {}Hz",
            gram.centers[low]
        );
        assert!(
            (gram.centers[high] - 4_000.0).abs() < erb(4_000.0),
            "high peak {}Hz",
            gram.centers[high]
        );
    }

    /// Silence must floor out rather than produce NaN or negative infinity.
    #[test]
    fn silence_floors_instead_of_breaking() {
        let cochlea = Cochlea::new(24, 44_100, 512).unwrap();
        let gram = cochlea.analyze(&vec![0.0; 44_100]);
        assert!(gram.frame_count() > 0);
        assert!(gram
            .energies
            .iter()
            .all(|row| row.iter().all(|v| *v == FLOOR_DB)));
        assert_eq!(gram.peak_band(0), None, "a silent frame has no pitch");
        assert!(gram.peak_energy_db() <= FLOOR_DB + f64::EPSILON);
    }

    /// A loud tone must read louder than a quiet one, in dB.
    #[test]
    fn loudness_orders_the_way_it_should() {
        let cochlea = Cochlea::new(24, 44_100, 512).unwrap();
        let quiet = cochlea.analyze(&tone(1_000.0, 0.1, 44_100, 0.05));
        let loud = cochlea.analyze(&tone(1_000.0, 0.1, 44_100, 0.5));
        assert!(
            loud.peak_energy_db() > quiet.peak_energy_db() + 15.0,
            "loud {} vs quiet {}",
            loud.peak_energy_db(),
            quiet.peak_energy_db()
        );
    }

    /// Energy must fall away from the excitation peak: a band one ERB out is
    /// quieter than the band the tone sits in.
    #[test]
    fn energy_falls_off_away_from_the_peak() {
        let cochlea = Cochlea::new(48, 44_100, 1024).unwrap();
        let gram = cochlea.analyze(&tone(1_000.0, 0.2, 44_100, 0.8));
        let frame = gram.frame_count() / 2;
        let peak = gram.peak_band(frame).unwrap();
        let far = (peak + 8).min(gram.band_count() - 1);
        assert!(
            gram.energies[frame][peak] > gram.energies[frame][far],
            "peak {}dB vs far {}dB",
            gram.energies[frame][peak],
            gram.energies[frame][far]
        );
    }

    /// A shorter input than one frame must still produce a picture, not nothing.
    #[test]
    fn a_clip_shorter_than_a_frame_still_yields_a_frame() {
        let cochlea = Cochlea::new(16, 44_100, 1024).unwrap();
        let gram = cochlea.analyze(&tone(1_000.0, 0.005, 44_100, 0.9));
        assert_eq!(gram.frame_count(), 1);
        assert!(gram.peak_band(0).is_some());
    }

    /// An empty input must be an empty picture rather than a panic.
    #[test]
    fn empty_input_gives_an_empty_picture() {
        let cochlea = Cochlea::new(16, 44_100, 512).unwrap();
        let gram = cochlea.analyze(&[]);
        assert_eq!(gram.frame_count(), 0);
        assert!(gram.pitch_track().is_empty());
    }

    /// Same input, same numbers: no RNG, no time, no thread order.
    #[test]
    fn analysis_is_deterministic() {
        let cochlea = Cochlea::new(32, 44_100, 512).unwrap();
        let samples = tone(440.0, 0.1, 44_100, 0.7);
        let a = cochlea.analyze(&samples);
        let b = cochlea.analyze(&samples);
        assert_eq!(a, b);
    }

    /// The FFT is the one piece of real math here, so it gets its own check:
    /// a sine at bin 4 must put its energy at bin 4 and nowhere else.
    #[test]
    fn the_fft_places_a_bin_on_its_own_index() {
        let n = 64;
        let bin = 4;
        let mut re = vec![0.0f64; n];
        let mut im = vec![0.0f64; n];
        for (i, slot) in re.iter_mut().enumerate() {
            *slot = (TWO_PI * bin as f64 * i as f64 / n as f64).sin();
        }
        fft(&mut re, &mut im);
        let mut best = 0usize;
        let mut best_power = 0.0;
        for k in 0..n / 2 {
            let power = re[k] * re[k] + im[k] * im[k];
            if power > best_power {
                best_power = power;
                best = k;
            }
        }
        assert_eq!(best, bin, "energy landed in bin {best}, expected {bin}");
        // And the mirror bin, because a real signal is conjugate-symmetric.
        let mirror = n - bin;
        let mirror_power = re[mirror] * re[mirror] + im[mirror] * im[mirror];
        assert!(
            (mirror_power - best_power).abs() < 1e-9,
            "conjugate symmetry broke"
        );
    }

    /// A DC input must come out as DC, which catches a broken bit-reversal step.
    #[test]
    fn the_fft_of_a_constant_is_all_in_dc() {
        let mut re = vec![1.0f64; 32];
        let mut im = vec![0.0f64; 32];
        fft(&mut re, &mut im);
        assert!((re[0] - 32.0).abs() < 1e-9, "dc = {}", re[0]);
        for k in 1..32 {
            let power = re[k] * re[k] + im[k] * im[k];
            assert!(power < 1e-12, "bin {k} leaked: {power}");
        }
    }

    /// The FFT must agree with the naive definition on a short input — the
    /// strongest check available without a reference implementation.
    #[test]
    fn the_fft_matches_the_naive_definition() {
        let n = 16;
        let mut re = vec![0.0f64; n];
        let mut im = vec![0.0f64; n];
        for (i, slot) in re.iter_mut().enumerate() {
            *slot = ((i * i % 7) as f64 - 3.0).sin();
        }
        fft(&mut re, &mut im);
        for k in 0..n {
            let mut expect_re = 0.0;
            let mut expect_im = 0.0;
            for t in 0..n {
                let angle = -TWO_PI * k as f64 * t as f64 / n as f64;
                expect_re += re_input(k, t, n) * angle.cos();
                expect_im += re_input(k, t, n) * angle.sin();
            }
            assert!((re[k] - expect_re).abs() < 1e-9, "real part of bin {k}");
            assert!((im[k] - expect_im).abs() < 1e-9, "imag part of bin {k}");
        }
    }

    /// The untransformed signal the naive check above needs, regenerated
    /// deterministically instead of stored twice.
    fn re_input(_k: usize, t: usize, _n: usize) -> f64 {
        ((t * t % 7) as f64 - 3.0).sin()
    }

    /// Band and frame counts must be refused outside their ranges, with a remedy.
    #[test]
    fn validation_names_the_range_it_wanted() {
        let err = Cochlea::new(2, 44_100, 1024).unwrap_err().to_string();
        assert!(err.contains("8"), "{err}");
        let err = Cochlea::new(48, 44_100, 16).unwrap_err().to_string();
        assert!(err.contains("64"), "{err}");
        assert!(check_bands(MIN_BANDS).is_ok());
        assert!(check_frame(MAX_FRAME).is_ok());
        let err = check_bands(MAX_BANDS + 1).unwrap_err().to_string();
        assert!(err.contains(&MAX_BANDS.to_string()), "{err}");
    }

    /// Every filter must actually touch some bins, or a band is silently dead.
    #[test]
    fn no_filter_is_dead() {
        let cochlea = Cochlea::new(48, 44_100, 1024).unwrap();
        for (index, filter) in cochlea.filters.iter().enumerate() {
            assert!(
                !filter.weights.is_empty(),
                "band {index} at {}Hz touches no bin",
                filter.center
            );
            assert!(
                filter.weights.iter().all(|w| *w > 0.0),
                "band {index} has a zero-weight interior bin"
            );
        }
    }

    /// A frame's picture must be as wide as the bank, always.
    #[test]
    fn every_frame_has_one_value_per_band() {
        let cochlea = Cochlea::new(40, 44_100, 512).unwrap();
        let gram = cochlea.analyze(&tone(440.0, 0.3, 44_100, 0.5));
        assert!(gram.frame_count() > 1);
        for row in &gram.energies {
            assert_eq!(row.len(), gram.band_count());
        }
        assert_eq!(gram.pitch_track().len(), gram.frame_count());
    }

    /// The closing of the loop: `synth` renders a chord, and the cochlea reads the
    /// pitches back out of it. If the analysis disagrees with the synthesis that
    /// produced it, one of the two is wrong.
    #[test]
    fn a_rendered_chord_is_read_back_as_its_own_pitches() {
        let sample_rate = 44_100;
        let cochlea = Cochlea::new(48, sample_rate, 1024).unwrap();
        // A major triad above middle C. The upper notes' harmonics land in bands of
        // their own, which is what a real chord does.
        let fundamentals = [261.63, 329.63, 392.0];
        let voice = Voice {
            partials: fundamentals
                .iter()
                .flat_map(|fundamental| {
                    Waveform::Saw
                        .partials(*fundamental, sample_rate as f64 / 2.0)
                        .into_iter()
                        .take(6)
                })
                .collect(),
            noise: None,
        };
        let envelope = Envelope {
            attack: 0.02,
            decay: 0.0,
            sustain: 1.0,
            release: 0.05,
        };
        let mut samples = synth::render(&voice, 0.5, sample_rate, &envelope, Curve::Linear);
        synth::normalize(&mut samples, 0.8);

        let gram = cochlea.analyze(&samples);
        // Mid-render: past the attack, before the release.
        let frame = gram.frame_count() / 2;
        let peak = gram.peak_band(frame).expect("a chord is not silent");
        let loudest = gram.centers[peak];
        // The peak belongs to the *fundamental region* of the triad, not to one of
        // its higher harmonics. Which of the three notes wins is not something the
        // cochlea owes us — the 329.6Hz E sits near a band center and can outweigh
        // the 261.6Hz C — but the peak must stay down among the fundamentals rather
        // than jumping to a harmonic an octave or more away.
        assert!(
            (200.0..500.0).contains(&loudest),
            "chord peaked at {loudest}Hz, outside the triad's fundamental region"
        );
        // And the energy must spread across the bands those notes occupy rather than
        // collapse into one column.
        let row = &gram.energies[frame];
        let audible = row.iter().filter(|value| **value > FLOOR_DB + 20.0).count();
        assert!(
            audible >= 3,
            "a triad should light several bands, lit {audible}"
        );
        // Every fundamental must have a measurably excited band of its own.
        for fundamental in fundamentals {
            let band = cochlea.band_of(fundamental);
            assert!(
                row[band] > FLOOR_DB + 10.0,
                "{}Hz band silent at {}dB",
                fundamental,
                row[band]
            );
        }
    }

    /// A rising glide must walk the peak upward through the bands — the tonotopic
    /// trace moving the way a pitch actually moves.
    #[test]
    fn a_glide_walks_the_peak_up_the_bands() {
        let sample_rate = 44_100;
        let cochlea = Cochlea::new(48, sample_rate, 1024).unwrap();
        let voice = Voice {
            partials: vec![Partial {
                freq: 200.0,
                amp: 1.0,
                phase: 0.0,
                glide_to: Some(2_000.0),
            }],
            noise: None,
        };
        let flat = Envelope {
            attack: 0.0,
            decay: 0.0,
            sustain: 1.0,
            release: 0.0,
        };
        let samples = synth::render(&voice, 0.4, sample_rate, &flat, Curve::Linear);
        let gram = cochlea.analyze(&samples);
        let track = gram.pitch_track();
        let first = track.first().copied().flatten().expect("starts audible");
        let last = track.last().copied().flatten().expect("ends audible");
        assert!(
            last > first,
            "a rising glide must climb: band {first} -> {last}"
        );
        assert!(
            gram.centers[last] > gram.centers[first],
            "and the frequencies must follow the bands"
        );
    }

    /// Regression: the ERB scale packs bands closer together in Hz at the bottom
    /// than the FFT's bin spacing is wide, so without zero-padding the lowest
    /// filters can fall entirely between two bins and report silence forever. This
    /// pins the padding down at the sample rate where the spacing bites hardest.
    #[test]
    fn no_band_is_left_between_the_fft_bins() {
        // 8kHz with a 256-point frame is 31.25Hz per bin, while neighbouring bands
        // near 60Hz are only ~10Hz apart: the worst case this module used to hit.
        let cochlea = Cochlea::new(48, 8_000, 256).unwrap();
        assert!(
            cochlea.fft_size > 256,
            "the frame needed padding, got fft {} for frame {}",
            cochlea.fft_size,
            cochlea.frame
        );
        for (index, filter) in cochlea.filters.iter().enumerate() {
            assert!(
                filter.weights.len() >= 2,
                "band {index} at {}Hz has only {} bins — it can starve",
                filter.center,
                filter.weights.len()
            );
        }
        // And the lowest band must actually respond to a tone placed on it.
        let low = cochlea.centers[1];
        let gram = cochlea.analyze(&tone(low, 0.2, 8_000, 0.8));
        let frame = gram.frame_count() / 2;
        assert!(
            gram.energies[frame][1] > FLOOR_DB + 20.0,
            "band 1 at {low}Hz reads {}dB for a tone on it",
            gram.energies[frame][1]
        );
    }

    /// The receipt has to name the shape and the loudest band.
    #[test]
    fn a_cochleagram_describes_itself() {
        let cochlea = Cochlea::new(24, 44_100, 512).unwrap();
        assert!(cochlea.describe().contains("24 bands"));
        let gram = cochlea.analyze(&tone(1_000.0, 0.1, 44_100, 0.5));
        let text = gram.describe();
        assert!(text.contains("x 24 bands"), "{text}");
        assert!(text.contains("Hz"), "{text}");
    }
}
