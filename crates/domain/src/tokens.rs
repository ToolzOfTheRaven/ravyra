//! Token estimation for the context window, plus live calibration against the
//! server's own accounting.
//!
//! M11: the character-class weights below were fitted against **one** server's
//! `usage.prompt_tokens` with roughly a 10% margin. The harness accepts any
//! OpenAI-compatible endpoint, and every model ships a different tokenizer, so
//! a fixed heuristic is wrong in one direction or the other: under-count and
//! the server rejects the request (it never truncates), over-count and
//! compaction fires far too early and burns a summarizer round for nothing.
//!
//! So the heuristic is no longer the whole answer. It is the *starting point*,
//! and once the server reports `usage.prompt_tokens` for a request we sent,
//! [`TokenCalibration`] learns the ratio between our estimate and the truth and
//! corrects future counts. It also fixes what a per-character heuristic can
//! never see: image tiles, chat-template overhead and tokenizer quirks are
//! folded into one measured number instead of being guessed.
//!
//! The heuristic stays the fallback — a server that reports nothing simply keeps
//! the documented weights, and `TokenProfile::Conservative` is the explicit
//! choice for an endpoint whose tokenizer is unknown.

/// Weight of one character class, in thousandths of a token.
///
/// Per-1000 integers keep the count in integer math; a single divisor is wrong
/// in both directions on the payloads this harness sends (code, JSON tool
/// results, tables, CJK, digits), where characters-per-token ranges from ~2 to
/// ~11.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassWeights {
    /// ASCII letters: cheap, they merge into word-pieces.
    pub ascii_letter: u32,
    /// ASCII digits: a BPE merges them poorly, roughly one token each.
    pub digit: u32,
    /// ASCII punctuation: `"`, `{`, `;`, `|` are near their own token.
    pub ascii_punct: u32,
    /// Ordinary spaces: mostly absorbed into the following word.
    pub space: u32,
    /// Newlines: a line break is its own token in most chat templates.
    pub newline: u32,
    /// Tabs: tool output is indented with them, priced like a newline.
    pub tab: u32,
    /// Cyrillic letters: roughly one token per three to four characters.
    pub cyrillic: u32,
    /// CJK ideographs, kana and hangul: roughly one token per two characters.
    pub cjk: u32,
    /// Accented Latin letters (ä ö ü ß é …): word-pieces split early, so one
    /// costs several times an ASCII letter.
    pub accented: u32,
    /// Anything else non-ASCII (emoji, box drawing, CJK punctuation …).
    pub other: u32,
}

impl ClassWeights {
    /// Token weight of one character, in thousandths.
    pub fn weight_of(self, character: char) -> u32 {
        match classify(character) {
            CharacterClass::AsciiLetter => self.ascii_letter,
            CharacterClass::Digit => self.digit,
            CharacterClass::AsciiPunctuation => self.ascii_punct,
            CharacterClass::Space => self.space,
            CharacterClass::Newline => self.newline,
            CharacterClass::Tab => self.tab,
            CharacterClass::Cyrillic => self.cyrillic,
            CharacterClass::Cjk => self.cjk,
            CharacterClass::AccentedLetter => self.accented,
            CharacterClass::Other => self.other,
        }
    }

    /// Multiply every class by `num/den`, rounding up.
    ///
    /// Derives [`CONSERVATIVE`] from [`GENERIC`] instead of hand-fitting a
    /// second set of numbers that would drift from the first. Test-only: the
    /// shipped tables are constants, and this is what keeps them honest.
    #[cfg(test)]
    fn scaled(self, num: u32, den: u32) -> Self {
        let scale =
            |weight: u32| (u64::from(weight) * u64::from(num)).div_ceil(u64::from(den)) as u32;
        Self {
            ascii_letter: scale(self.ascii_letter),
            digit: scale(self.digit),
            ascii_punct: scale(self.ascii_punct),
            space: scale(self.space),
            newline: scale(self.newline),
            tab: scale(self.tab),
            cyrillic: scale(self.cyrillic),
            cjk: scale(self.cjk),
            accented: scale(self.accented),
            other: scale(self.other),
        }
    }
}

/// Weights fitted against the local development server with a ~10% safety
/// margin: over-counting fires compaction slightly early, under-counting gets
/// the request rejected — the failure mode this module exists to prevent.
///
/// **Calibration target:** one OpenAI-compatible server serving a Qwen-family
/// MoE model. That is a single data point, which is exactly why
/// [`TokenCalibration`] exists — every other endpoint corrects from here.
pub const GENERIC: ClassWeights = ClassWeights {
    ascii_letter: 215,
    digit: 1_240,
    ascii_punct: 650,
    space: 115,
    newline: 1_490,
    tab: 1_115,
    cyrillic: 280,
    cjk: 490,
    accented: 1_050,
    other: 900,
};

/// Prices every class 25% above [`GENERIC`], for an endpoint whose tokenizer is
/// unknown.
///
/// Deliberate asymmetry: over-counting costs an early compaction, under-counting
/// costs a rejected request and a lost turn. When nothing is known about a
/// server, err on the expensive side. Live calibration overrides this as soon
/// as the server reports usage, so the penalty is temporary.
pub const CONSERVATIVE: ClassWeights = ClassWeights {
    ascii_letter: 269,
    digit: 1_550,
    ascii_punct: 813,
    space: 144,
    newline: 1_863,
    tab: 1_394,
    cyrillic: 350,
    cjk: 613,
    accented: 1_313,
    other: 1_125,
};

/// Which set of character weights to estimate with.
///
/// Persisted as `token_profile` in `models.yaml`, because the right answer is a
/// property of the endpoint, not of the harness.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TokenProfile {
    /// The fitted default. Correct for the calibration target, corrected by
    /// [`TokenCalibration`] everywhere else.
    #[default]
    Generic,
    /// Every class priced 25% higher: for an endpoint whose tokenizer is
    /// unknown, where an early compaction beats a rejected request.
    Conservative,
}

impl TokenProfile {
    /// The weights this profile estimates with.
    pub fn weights(self) -> ClassWeights {
        match self {
            TokenProfile::Generic => GENERIC,
            TokenProfile::Conservative => CONSERVATIVE,
        }
    }

    /// Display name for the status line and the `/model` dialog.
    pub fn label(self) -> &'static str {
        match self {
            TokenProfile::Generic => "generic",
            TokenProfile::Conservative => "conservative",
        }
    }

    /// Parse a profile name (case/separator insensitive).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().replace(['-', ' '], "_").as_str() {
            "generic" | "default" | "auto" => Some(Self::Generic),
            "conservative" | "safe" | "pessimistic" => Some(Self::Conservative),
            _ => None,
        }
    }

    /// Profile names, for the `/model` dialog and error messages.
    pub const NAMES: [&'static str; 2] = ["generic", "conservative"];
}

/// The token-costing class of one character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CharacterClass {
    AsciiLetter,
    Digit,
    AsciiPunctuation,
    Space,
    Newline,
    Tab,
    Cyrillic,
    Cjk,
    AccentedLetter,
    Other,
}

/// Classify one character for token costing.
///
/// The CJK ranges cover the blocks that actually appear in sessions (kana, CJK
/// ideographs, hangul, CJK punctuation); everything else non-ASCII is one coarse
/// class, because a tokenizer's behaviour there is unpredictable enough that a
/// flat charge is the honest answer.
fn classify(character: char) -> CharacterClass {
    let code = character as u32;
    if code == b'\n' as u32 {
        return CharacterClass::Newline;
    }
    if code == b'\t' as u32 {
        return CharacterClass::Tab;
    }
    if character.is_whitespace() {
        return CharacterClass::Space;
    }
    if code < 0x80 {
        return if character.is_ascii_alphabetic() {
            CharacterClass::AsciiLetter
        } else if character.is_ascii_digit() {
            CharacterClass::Digit
        } else {
            CharacterClass::AsciiPunctuation
        };
    }
    if is_cjk(code) {
        return CharacterClass::Cjk;
    }
    if (0x0400..=0x06FF).contains(&code) {
        return CharacterClass::Cyrillic;
    }
    if is_accented_latin(code) {
        return CharacterClass::AccentedLetter;
    }
    CharacterClass::Other
}

/// CJK ideographs plus the kana, hangul and CJK-punctuation blocks.
fn is_cjk(code: u32) -> bool {
    (0x3000..=0x303F).contains(&code) // CJK symbols and punctuation
        || (0x3040..=0x30FF).contains(&code) // hiragana + katakana
        || (0x3400..=0x4DBF).contains(&code) // ext A
        || (0x4E00..=0x9FFF).contains(&code) // unified ideographs
        || (0xAC00..=0xD7AF).contains(&code) // hangul syllables
        || (0xF900..=0xFAFF).contains(&code) // compatibility ideographs
}

/// True for accented Latin letters (ä ö ü ß é ñ …) and Greek.
///
/// A range table rather than a Unicode crate: the estimate only has to tell
/// "letter that tokenizers split" apart from "symbol or emoji", and these are
/// the blocks that appear in real sessions. Anything outside falls to `Other`.
fn is_accented_latin(code: u32) -> bool {
    (0x00C0..=0x024F).contains(&code) // Latin Extended-A/B
        || (0x1E00..=0x1EFF).contains(&code) // Latin Extended Additional
        || (0x0370..=0x03FF).contains(&code) // Greek and Coptic
}

/// Raw character-class weight of `text`, in thousandths of a token.
///
/// The un-rounded counterpart of [`estimate_with`], and the only correct way to
/// cost a *fragment* of a longer text. [`estimate_with`] rounds up, so summing
/// its results per chunk charges a whole token for every partial one: a stream
/// delivered as 500 two-character chunks would report ~500 tokens instead of
/// ~50. Sum the raw weight and divide once, at the end.
pub fn weight_sum(weights: ClassWeights, text: &str) -> u64 {
    let mut weighted = 0u64;
    for character in text.chars() {
        weighted += u64::from(weights.weight_of(character));
    }
    weighted
}

/// Estimate tokens in `text` with explicit weights.
///
/// Rounds up: a partial token still occupies the window.
pub fn estimate_with(weights: ClassWeights, text: &str) -> usize {
    weight_sum(weights, text).div_ceil(1_000) as usize
}

/// Estimate tokens in `text` with the default profile's weights.
pub fn estimate(text: &str) -> usize {
    estimate_with(GENERIC, text)
}

// ---------------------------------------------------------------------------
// Live calibration against the server's own usage accounting
// ---------------------------------------------------------------------------

/// One thousandths-per-mille correction factor: 1000 means the estimate is
/// exact, 2000 means the server counted twice what we predicted.
const EXACT_MILLI: u32 = 1_000;

/// Ratio outside this band is treated as noise and not chased.
const NOISE_BAND_MILLI: u32 = 50;

/// Samples required before any correction is applied, so one unusual response
/// cannot move the count for the rest of the session.
const MIN_SAMPLES: usize = 2;

/// Weight of one new observation in the moving average, in thousandths (250 =
/// 1/4). Expressed in the same units as the ratio so the blend is one integer
/// expression instead of two divisions that would each round independently.
const NEW_SAMPLE_MILLI: u32 = 250;
const OLD_SAMPLE_MILLI: u32 = EXACT_MILLI - NEW_SAMPLE_MILLI;

/// Hard clamps on the correction, so a single malformed or bizarre report can
/// never make the count useless in either direction.
const RATIO_MIN_MILLI: u32 = 500;
const RATIO_MAX_MILLI: u32 = 4_000;

/// Running correction between our estimate and the server's own count.
///
/// The server reports `usage.prompt_tokens` for a request; we know what we
/// estimated for that same request. The ratio is the ground truth for *this*
/// endpoint and *this* model, including everything a character heuristic cannot
/// see — image tiles, chat-template overhead, tokenizer quirks.
#[derive(Clone, Copy, Debug)]
pub struct TokenCalibration {
    /// Moving average of the correction, in thousandths.
    ratio_milli: u32,
    samples: usize,
}

impl Default for TokenCalibration {
    fn default() -> Self {
        Self {
            // Start at "the estimate is exact": the weights already carry their
            // own margin, so an uncalibrated session behaves exactly as before.
            ratio_milli: EXACT_MILLI,
            samples: 0,
        }
    }
}

impl TokenCalibration {
    /// Whether a correction is being applied yet.
    pub fn is_active(&self) -> bool {
        self.samples >= MIN_SAMPLES
    }

    /// Observations folded in so far, and the current correction in
    /// thousandths (1000 = no correction).
    ///
    /// Read by the tests that pin the convergence behaviour; the runtime path
    /// only ever calls [`observe`](Self::observe) and [`apply`](Self::apply).
    #[cfg(test)]
    fn samples(&self) -> usize {
        self.samples
    }

    #[cfg(test)]
    fn ratio_milli(&self) -> u32 {
        self.ratio_milli
    }

    /// Fold one (estimate, server-reported) pair into the calibration.
    ///
    /// `estimated` is what the meter produced for that request — the calibrated
    /// value once a correction is active, the raw heuristic while it is not —
    /// and `reported` is the server's own count for the same request. The two
    /// are only comparable after undoing the correction: the quotient is
    /// multiplied back by the factor [`apply`](Self::apply) actually used, which
    /// recovers the true ratio. De-flating matters because a blend's fixed point
    /// sits where observed equals target: feed it the deflated quotient and that
    /// point lands at 1000·√ρ, leaving a permanent residual undercount (≈20% at
    /// ρ=1.56×) that no amount of samples ever removes — the mechanism behind
    /// the usage reading low and compaction starting late.
    ///
    /// Asymmetric on purpose. Under-counting is corrected **in full**: it is the
    /// failure that overflows the window and gets the request rejected. Over-
    /// counting is corrected only **half-way**, because it merely compacts early
    /// — and chasing a downward correction aggressively is exactly how a harness
    /// ends up under-counting on the next, differently-shaped request.
    ///
    /// The first usable report is **adopted outright** instead of blended from
    /// 1000: blending approaches ρ from below, and the residual undercount is
    /// precisely the direction that overflows the window. [`MIN_SAMPLES`] still
    /// gates [`apply`](Self::apply), so a bizarre first report cannot move the
    /// count — it only seeds what the blend starts from, and the second report
    /// can still correct it.
    pub fn observe(&mut self, estimated: usize, reported: usize) {
        if estimated == 0 || reported == 0 {
            return;
        }
        // De-flation uses the factor `apply` really used: nothing while gated
        // (apply returns the raw estimate), `ratio_milli` once active.
        let applied = if self.is_active() {
            u64::from(self.ratio_milli)
        } else {
            u64::from(EXACT_MILLI)
        };
        // Clamped before the cast so an absurd report cannot overflow u32 on
        // its way to the band clamp below.
        let ratio = ((reported as u64).saturating_mul(applied) / (estimated as u64))
            .min(u64::from(RATIO_MAX_MILLI)) as u32;
        let target = if ratio >= EXACT_MILLI {
            ratio
        } else {
            EXACT_MILLI - (EXACT_MILLI - ratio) / 2
        };
        let target = target.clamp(RATIO_MIN_MILLI, RATIO_MAX_MILLI);
        // Inside the noise band the estimate is already right; pull toward exact
        // instead of storing a wobble as if it were drift.
        let target = if target.abs_diff(EXACT_MILLI) <= NOISE_BAND_MILLI {
            EXACT_MILLI
        } else {
            target
        };
        if self.samples == 0 {
            // First ground truth: seed the correction with it outright.
            self.ratio_milli = target;
        } else {
            // Blend in the new observation, one integer expression so the two
            // halves cannot round apart from each other.
            let blended = u64::from(self.ratio_milli) * u64::from(OLD_SAMPLE_MILLI)
                + u64::from(target) * u64::from(NEW_SAMPLE_MILLI);
            self.ratio_milli = (blended / u64::from(EXACT_MILLI)) as u32;
        }
        self.samples += 1;
    }

    /// Apply the learned correction to one estimate, rounding up.
    ///
    /// Rounds up because the corrected number is the one compared against the
    /// trigger line: a rounded-down correction would quietly under-count.
    pub fn apply(&self, estimated: usize) -> usize {
        if !self.is_active() {
            return estimated;
        }
        let scaled = estimated as u64 * u64::from(self.ratio_milli) + 999;
        (scaled / 1_000) as usize
    }

    /// Forget everything learned.
    ///
    /// Forget everything learned. Called when the model or tokenizer profile
    /// changes, because a correction measured against the wrong tokenizer is
    /// worse than none.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    /// The reason `weight_sum` exists: per-chunk rounding inflates a stream.
    /// A reply cut into small chunks must cost the same as the same reply whole.
    #[test]
    fn summing_raw_weight_over_fragments_matches_estimating_the_whole_text() {
        let text = "the quick brown fox jumps over the lazy dog".repeat(12);
        let whole = estimate_with(GENERIC, &text);

        // One character per chunk: the worst case for per-chunk rounding.
        let per_character: u64 = text
            .chars()
            .map(|c| weight_sum(GENERIC, &c.to_string()))
            .sum();
        assert_eq!(
            per_character.div_ceil(1_000) as usize,
            whole,
            "raw weight must be additive across fragments"
        );

        // And the naive approach it replaces is demonstrably wrong here.
        let naive: usize = text
            .chars()
            .map(|c| estimate_with(GENERIC, &c.to_string()))
            .sum();
        assert!(
            naive > whole,
            "per-chunk estimate_with must over-count, else the test proves nothing: \
             {naive} vs {whole}"
        );
    }

    #[test]
    fn estimate_rounds_up() {
        assert_eq!(estimate(""), 0);
        // Four letters = 860 thousandths, rounded up to one token.
        assert_eq!(estimate("abcd"), 1);
        assert_eq!(estimate("abcde"), 2);
        // 1000 letters = 215_000 thousandths.
        assert_eq!(estimate(&"x".repeat(1_000)), 215);
    }

    /// The point of the class weights: a single divisor is wrong in both
    /// directions, so each class has to be priced on its own.
    #[test]
    fn estimate_prices_hard_classes_above_letters() {
        let letters = estimate(&"a".repeat(100));
        let digits = estimate(&"1".repeat(100));
        let punctuation = estimate(&"|".repeat(100));
        assert!(digits > letters, "digits must cost more than letters");
        assert!(
            punctuation > letters,
            "punctuation must cost more than letters"
        );
    }

    #[test]
    fn estimate_counts_characters_not_bytes() {
        assert_eq!(estimate("ä"), 2);
        let german = "äöü".repeat(400); // 1200 chars, 2400 bytes
        assert_eq!(estimate(&german), 1260);
    }

    /// M11: the conservative profile must actually be more expensive, and by a
    /// known factor — a "safe" profile that counts less is worse than none.
    #[test]
    fn the_conservative_profile_costs_more_than_the_default() {
        for sample in [
            "fn main() {}",
            "const X: usize = 4_096;",
            "你好，世界",
            "äöüß éèê",
            "|{};\n\t",
        ] {
            let generic = estimate_with(TokenProfile::Generic.weights(), sample);
            let conservative = estimate_with(TokenProfile::Conservative.weights(), sample);
            assert!(
                conservative >= generic,
                "conservative must never count less than generic: {sample:?}"
            );
        }
        // And it is materially higher, not a rounding nudge.
        let sample = "the quick brown fox jumps over the lazy dog".repeat(20);
        let generic = estimate_with(TokenProfile::Generic.weights(), &sample);
        let conservative = estimate_with(TokenProfile::Conservative.weights(), &sample);
        assert!(
            conservative * 4 >= generic * 5,
            "conservative should be ~25% above generic: {generic} vs {conservative}"
        );
    }

    #[test]
    fn profile_names_parse_case_and_separator_insensitively() {
        assert_eq!(
            TokenProfile::from_name("Generic"),
            Some(TokenProfile::Generic)
        );
        assert_eq!(
            TokenProfile::from_name("conservative"),
            Some(TokenProfile::Conservative)
        );
        assert_eq!(
            TokenProfile::from_name(" Conservative "),
            Some(TokenProfile::Conservative)
        );
        assert_eq!(
            TokenProfile::from_name("safe"),
            Some(TokenProfile::Conservative)
        );
        assert_eq!(TokenProfile::from_name("nonsense"), None);
    }

    /// The conservative weights are derived from the generic ones, so a change
    /// to the fitted set propagates instead of leaving two hand-fitted tables.
    #[test]
    fn the_conservative_weights_are_the_generic_ones_scaled_up() {
        assert_eq!(CONSERVATIVE, GENERIC.scaled(5, 4));
    }

    #[test]
    fn an_uncalibrated_session_counts_exactly_what_the_heuristic_says() {
        let calibration = TokenCalibration::default();
        assert!(!calibration.is_active());
        assert_eq!(calibration.ratio_milli(), EXACT_MILLI);
        assert_eq!(calibration.apply(1_234), 1_234);
        assert_eq!(calibration.samples(), 0);
    }

    /// The whole point of M11: a server that counts twice what we predicted must
    /// pull the count up — all the way to the true ratio, and only after it has
    /// been observed more than once. This is also the guard for the de-flation:
    /// the pre-fix blend converged to 1000·√ρ (~1414 here) and left the count
    /// permanently under, which is what made the usage read low and compaction
    /// start late. Revert the de-flation and the ρ assertions go red.
    #[test]
    fn under_counting_is_corrected_to_the_true_ratio_not_its_square_root() {
        let mut calibration = TokenCalibration::default();

        // Round 1 (gated): the raw estimate goes in, the report seeds the
        // correction, but apply still returns the untouched estimate.
        calibration.observe(1_000, 2_000);
        assert!(
            !calibration.is_active(),
            "one sample is not enough to move it"
        );
        assert_eq!(calibration.apply(1_000), 1_000);
        assert_eq!(calibration.ratio_milli(), 2_000, "first report seeds it");

        // Round 2 (still gated): apply returned the raw estimate, so the pair
        // is comparable as-is and the correction activates at exactly ρ.
        calibration.observe(1_000, 2_000);
        assert!(calibration.is_active());
        assert_eq!(calibration.ratio_milli(), 2_000);

        // Round 3+ (active): the worker feeds back the *calibrated* estimate,
        // exactly as `Worker` does — the de-flated ratio stays pinned at ρ.
        for _ in 0..10 {
            let estimated = calibration.apply(1_000);
            calibration.observe(estimated, 2_000);
        }
        assert_eq!(
            calibration.ratio_milli(),
            2_000,
            "fixed point must be ρ, not √ρ"
        );
        assert_eq!(calibration.apply(1_000), 2_000);
    }

    /// Over-counting is corrected half-way, never in full: chasing a downward
    /// correction aggressively is how a harness starts under-counting later.
    #[test]
    fn over_counting_is_corrected_only_half_way() {
        let mut calibration = TokenCalibration::default();
        // The server reports half of what we estimated.
        for _ in 0..20 {
            calibration.observe(2_000, 1_000);
        }
        let corrected = calibration.apply(2_000);
        assert!(
            corrected > 1_000,
            "must not fully chase the downward report"
        );
        assert!(
            corrected < 2_000,
            "but it should still come down: {corrected}"
        );
    }

    /// A report inside the noise band is not drift and must not be stored as one.
    #[test]
    fn a_report_inside_the_noise_band_does_not_move_the_count() {
        let mut calibration = TokenCalibration::default();
        for _ in 0..20 {
            calibration.observe(1_000, 1_010); // 1% off
        }
        assert!(!calibration.is_active() || calibration.ratio_milli() == EXACT_MILLI);
        assert_eq!(calibration.apply(5_000), 5_000);
    }

    /// One bizarre report must not wreck the count for the rest of the session.
    #[test]
    fn the_correction_is_clamped_to_a_sane_band() {
        let mut calibration = TokenCalibration::default();
        for _ in 0..50 {
            calibration.observe(100, 10_000_000); // absurd
        }
        assert!(
            calibration.ratio_milli() <= RATIO_MAX_MILLI,
            "ratio {} escaped the clamp",
            calibration.ratio_milli()
        );

        let mut other = TokenCalibration::default();
        for _ in 0..50 {
            other.observe(1_000_000, 1); // also absurd
        }
        assert!(other.ratio_milli() >= RATIO_MIN_MILLI);
    }

    /// Degenerate reports are ignored rather than dividing by zero or storing a
    /// nonsense ratio.
    #[test]
    fn zero_estimates_and_zero_reports_are_ignored() {
        let mut calibration = TokenCalibration::default();
        calibration.observe(0, 500);
        calibration.observe(500, 0);
        assert_eq!(calibration.samples(), 0);
        assert_eq!(calibration.apply(100), 100);
    }

    #[test]
    fn a_reset_forgets_everything_learned() {
        let mut calibration = TokenCalibration::default();
        for _ in 0..5 {
            calibration.observe(1_000, 3_000);
        }
        assert!(calibration.is_active());
        calibration.reset();
        assert!(!calibration.is_active());
        assert_eq!(calibration.ratio_milli(), EXACT_MILLI);
    }

    /// The corrected count rounds up: it is compared against the trigger line, so
    /// rounding down would quietly under-count.
    #[test]
    fn the_corrected_count_rounds_up() {
        let calibration = TokenCalibration {
            ratio_milli: 1_500,
            samples: MIN_SAMPLES,
        };
        // 1 token * 1.5 = 1.5 -> 2.
        assert_eq!(calibration.apply(1), 2);
        assert_eq!(calibration.apply(0), 0);
    }
}

/// Tokens charged for one substantial image attachment (Review 3.1).
///
/// A base64 image is up to 8 MB, but vision models tile the pixels rather than
/// tokenizing the payload — a few hundred to a few thousand tokens. The old
/// estimate rendered `[image]` (~2 tokens), so any session with attachments was
/// massively under-counted and the request overflowed the real window. This is
/// deliberately an over-estimate: overflowing is the expensive failure.
pub const IMAGE_TOKENS: usize = 1_536;
/// Pixels per token, calibrated against a real overflow (~160 px/token).
/// Deliberately not the more generous ~750 some encoders use.
const PIXELS_PER_IMAGE_TOKEN: usize = 160;
const IMAGE_TOKENS_MIN: usize = 64;
const IMAGE_TOKENS_MAX: usize = 16_384;
/// Bytes read from a PNG to reach IHDR (signature + chunk length + IHDR +
/// width + height).
pub const PNG_HEADER_BYTES: usize = 24;
/// Bytes scanned in a JPEG to find its start-of-frame marker.
pub const JPEG_HEADER_SCAN_BYTES: usize = 64 * 1024;
/// Data-URL payloads at or below this many characters are charged as text.
pub const IMAGE_BASE64_TEXT_CHARS: usize = 4_096;
/// Per-message serialization overhead (role, separators).
pub const MESSAGE_OVERHEAD_TOKENS: usize = 4;

/// Price one image from the leading decoded header bytes (PNG IHDR / JPEG SOF).
/// An unparseable or empty header falls back to the safe flat charge.
pub fn image_tokens_from_header(header: &[u8]) -> usize {
    let Some((width, height)) = png_dimensions(header).or_else(|| jpeg_dimensions(header)) else {
        return IMAGE_TOKENS;
    };
    let pixels = (width as usize).saturating_mul(height as usize);
    pixels
        .saturating_div(PIXELS_PER_IMAGE_TOKEN)
        .clamp(IMAGE_TOKENS_MIN, IMAGE_TOKENS_MAX)
}

/// PNG dimensions from IHDR, the first chunk after the signature.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < PNG_HEADER_BYTES || bytes[..8] != SIGNATURE {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

/// JPEG dimensions from the first start-of-frame marker (SOF0..SOF15, minus
/// the Huffman/arithmetic/JPEG-extensions tables that share that range).
///
/// A segment is `FF <code> <length:2> <payload>`. After skipping fill bytes
/// `index` sits *on* the code, so relative to it: length at +1, precision at
/// +3, height at +4, width at +6, and the next segment at +2+length.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut index = 2;
    while index + 7 < bytes.len() {
        while index < bytes.len() && bytes[index] == 0xFF {
            index += 1;
        }
        let code = *bytes.get(index)?;
        if code == 0x01 || (0xD0..=0xD7).contains(&code) {
            index += 2;
            continue;
        }
        if code == 0xDA || code == 0xD9 {
            return None;
        }
        let length = u16::from_be_bytes([bytes[index + 1], bytes[index + 2]]) as usize;
        if length < 2 {
            return None;
        }
        let is_sof = (0xC0..=0xCF).contains(&code) && !matches!(code, 0xC4 | 0xC8 | 0xCC);
        if is_sof {
            let height = u16::from_be_bytes([bytes[index + 4], bytes[index + 5]]) as u32;
            let width = u16::from_be_bytes([bytes[index + 6], bytes[index + 7]]) as u32;
            return (width > 0 && height > 0).then_some((width, height));
        }
        index += 2 + length;
    }
    None
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes
    }

    #[test]
    fn png_dimensions_price_the_image() {
        // 16000 pixels / 160 = 100 tokens.
        assert_eq!(image_tokens_from_header(&png(160, 100)), 100);
    }

    #[test]
    fn tiny_and_huge_images_are_clamped() {
        assert_eq!(image_tokens_from_header(&png(1, 1)), IMAGE_TOKENS_MIN);
        assert_eq!(
            image_tokens_from_header(&png(10_000, 10_000)),
            IMAGE_TOKENS_MAX
        );
    }

    #[test]
    fn unparseable_header_uses_the_safe_flat_charge() {
        assert_eq!(image_tokens_from_header(&[]), IMAGE_TOKENS);
        assert_eq!(image_tokens_from_header(b"not a png"), IMAGE_TOKENS);
    }

    #[test]
    fn jpeg_sof_after_an_app0_segment_is_found() {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        bytes.extend_from_slice(&[0; 14]);
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&100u16.to_be_bytes());
        bytes.extend_from_slice(&160u16.to_be_bytes());
        assert_eq!(image_tokens_from_header(&bytes), 100);
    }
}
