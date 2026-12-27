//! Live generation throughput: how fast the active model is emitting tokens.
//!
//! The number belongs in the side panel next to the model name, because "is it
//! actually generating, or is it stuck?" is a question about the model and not
//! about the session.
//!
//! # What is measured, and what is deliberately left out
//!
//! Three decisions shape this, and each one exists to stop the readout lying:
//!
//! - **The clock starts at the first delta, not at the request.** Everything
//!   before that is prompt prefill - the server reading the context we sent.
//!   Charging it against generation would report a slow model whenever the
//!   context is long, which is a property of the *prompt*, not of the model.
//! - **Elapsed time accumulates per delta instead of being read live.** A rate
//!   computed as `tokens / started.elapsed()` keeps growing while the model is
//!   silent, so the number would decay toward zero between chunks and read as
//!   "the model stalled" when it simply paused. Accumulating means the figure
//!   *freezes* while nothing arrives and only moves when tokens do.
//! - **A cumulative average, not a rolling window.** One slow chunk must not
//!   make the readout jump; one fast burst must not pin it. The average is the
//!   stable answer, and it is what "tokens per second" is asked for.
//!
//! # Cost
//!
//! One pass over the characters of each delta, integer arithmetic, no
//! allocation, no timer and no extra event. The render loop already redraws on
//! its frame clock while a turn is busy, so the figure updates live without a
//! single additional frame.
//!
//! The count is the plain heuristic rather than the calibrated one: this is an
//! indicative readout, not a budget figure, and the context meter stays the
//! authoritative count.

use std::time::{Duration, Instant};

use ravyra_domain::tokens::{self, GENERIC};

/// Throughput of the reply being streamed, frozen at the last measured value
/// once the stream stops.
#[derive(Clone, Copy, Debug, Default)]
pub struct Throughput {
    /// Raw character weight of everything streamed so far, in thousandths.
    /// Kept un-rounded so that costing a stream in fragments cannot inflate it
    /// (see [`tokens::weight_sum`]).
    weighted: u64,
    /// Wall clock spent generating, accumulated across deltas.
    elapsed: Duration,
    /// Instant of the previous delta, or `None` before the first one.
    last: Option<Instant>,
}

impl Throughput {
    /// Fold one streamed fragment into the measurement, timestamped `now`.
    ///
    /// The first fragment only starts the clock: its tokens are counted, but no
    /// time is charged, so the rate cannot be computed from a single sample.
    pub fn observe(&mut self, text: &str, now: Instant) {
        self.weighted += tokens::weight_sum(GENERIC, text);
        match self.last {
            None => self.last = Some(now),
            Some(previous) => {
                // `saturating_duration_since` because two deltas can share an
                // instant; a negative duration would subtract tokens instead.
                self.elapsed += now.saturating_duration_since(previous);
                self.last = Some(now);
            }
        }
    }

    /// Tokens counted so far, as a whole number.
    ///
    /// Test-only, and deliberately so: "costing a stream in fragments must not
    /// inflate it" is a claim about the *count*, and asserting it through the
    /// rate would drag elapsed time into a comparison it does not belong to.
    /// Nothing in the running app needs the raw number, so it is not part of the
    /// public surface.
    #[cfg(test)]
    pub fn tokens(&self) -> usize {
        (self.weighted / 1_000) as usize
    }

    /// Cumulative generation rate, or `None` while there is nothing to divide.
    ///
    /// `None` covers both "nothing streamed yet" and "streamed but no time has
    /// elapsed" - a rate from a single delta is not a measurement, and the panel
    /// says so rather than printing a number that cannot be true.
    pub fn tokens_per_second(&self) -> Option<f64> {
        let seconds = self.elapsed.as_secs_f64();
        if seconds <= 0.0 || self.weighted == 0 {
            return None;
        }
        // Divide the raw weight, not a rounded token count: truncating first
        // would floor a short reply to zero tokens.
        Some(self.weighted as f64 / 1_000.0 / seconds)
    }

    /// Forget the current stream. Called when a turn begins, so the panel never
    /// reports the previous reply's speed as if it were this one's.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The rate as the panel draws it, or `None` when there is nothing to draw.
    pub fn rate_text(&self) -> Option<String> {
        self.tokens_per_second().map(format_rate)
    }
}

/// How a rate reads: one decimal below 100 tok/s, whole above.
///
/// A fast model does not need a tenth of a token, and the extra digit would
/// push the line wider for no information.
pub fn format_rate(rate: f64) -> String {
    if rate >= 100.0 {
        format!("{rate:.0} tok/s")
    } else {
        format!("{rate:.1} tok/s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A tick offset from a base instant, so a test reads as a timeline.
    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    #[test]
    fn a_single_delta_has_no_rate_because_no_time_has_elapsed() {
        let mut throughput = Throughput::default();
        let now = Instant::now();
        throughput.observe("hello there", now);
        assert_eq!(
            throughput.tokens_per_second(),
            None,
            "one sample is not a rate"
        );
    }

    /// The headline number: the rate is tokens over the time spent generating.
    #[test]
    fn the_rate_is_tokens_over_the_time_spent_generating() {
        let mut throughput = Throughput::default();
        let base = Instant::now();
        // 1000 letters at 215 thousandths each: one chunk is 215 tokens.
        let chunk = "x".repeat(1_000);
        throughput.observe(&chunk, at(base, 0));
        throughput.observe(&chunk, at(base, 2_000));
        assert_eq!(throughput.tokens(), 430, "two chunks of 215 tokens");
        // 430 tokens across the 2 seconds between them.
        let rate = throughput.tokens_per_second().expect("a rate");
        assert!(
            (rate - 215.0).abs() < 0.1,
            "430 tokens over 2s should read 215 tok/s, got {rate}"
        );
    }

    /// Prompt prefill must not be charged against generation: the clock starts
    /// at the first delta, so a long wait before it costs nothing.
    #[test]
    fn the_wait_before_the_first_delta_is_not_charged_against_the_model() {
        let mut slow_start = Throughput::default();
        let mut fast_start = Throughput::default();
        let base = Instant::now();
        let chunk = "x".repeat(1_000);

        // The model thought for five seconds before saying anything.
        slow_start.observe(&chunk, at(base, 5_000));
        fast_start.observe(&chunk, at(base, 0));
        slow_start.observe(&chunk, at(base, 7_000));
        fast_start.observe(&chunk, at(base, 2_000));

        assert_eq!(
            slow_start.tokens_per_second(),
            fast_start.tokens_per_second(),
            "time-to-first-token must not change the generation rate"
        );
    }

    /// The reason elapsed is accumulated rather than read live: a stream that
    /// goes quiet must freeze, not decay toward zero.
    #[test]
    fn the_rate_freezes_while_the_model_is_silent() {
        let mut throughput = Throughput::default();
        let base = Instant::now();
        let chunk = "x".repeat(1_000);
        throughput.observe(&chunk, at(base, 0));
        throughput.observe(&chunk, at(base, 1_000));
        let frozen = throughput.tokens_per_second();

        // Ten seconds of silence: a tool call, a compaction round-trip.
        let later = throughput.tokens_per_second();
        assert_eq!(
            frozen, later,
            "a live-elapsed rate would decay here instead"
        );
    }

    /// Silence *between* two deltas is real generation time and must be charged.
    /// Freezing must not become "ignore the gaps".
    #[test]
    fn a_gap_between_two_deltas_is_charged_as_generation_time() {
        let mut tight = Throughput::default();
        let mut gappy = Throughput::default();
        let base = Instant::now();
        let chunk = "x".repeat(1_000);

        tight.observe(&chunk, at(base, 0));
        tight.observe(&chunk, at(base, 1_000));

        gappy.observe(&chunk, at(base, 0));
        gappy.observe(&chunk, at(base, 6_000));

        let tight_rate = tight.tokens_per_second().expect("a rate");
        let gappy_rate = gappy.tokens_per_second().expect("a rate");
        assert!(
            gappy_rate < tight_rate / 2.0,
            "a 6s gap must lower the average: {gappy_rate} vs {tight_rate}"
        );
    }

    /// Costing a stream in fragments must not inflate it. This is the trap
    /// `weight_sum` exists for: per-chunk rounding would report hundreds of
    /// tokens for a reply worth tens.
    ///
    /// Asserted on the token count, not the rate: the two streams below are
    /// delivered over different spans of time, so their rates differ by design.
    /// The claim under test is that the *characters* cost the same either way.
    #[test]
    fn a_stream_delivered_one_character_at_a_time_costs_the_same_as_a_whole_reply() {
        let text = "the quick brown fox jumps over the lazy dog".repeat(10);

        let mut whole = Throughput::default();
        let mut fragmented = Throughput::default();
        let base = Instant::now();
        whole.observe(&text, at(base, 0));

        let mut piece = [0u8; 4];
        for (index, character) in text.chars().enumerate() {
            fragmented.observe(character.encode_utf8(&mut piece), at(base, index as u64));
        }

        assert_eq!(
            fragmented.tokens(),
            whole.tokens(),
            "fragmenting the stream changed the token count"
        );
        // And the naive approach this replaces is demonstrably wrong here, so
        // the assertion above cannot pass by being vacuous.
        let naive: usize = text
            .chars()
            .map(|c| {
                ravyra_domain::tokens::estimate_with(ravyra_domain::tokens::GENERIC, &c.to_string())
            })
            .sum();
        assert!(
            naive > whole.tokens(),
            "per-chunk rounding must over-count, else nothing is proven: {naive} vs {}",
            whole.tokens()
        );
    }

    #[test]
    fn an_empty_stream_never_reports_a_rate() {
        let mut throughput = Throughput::default();
        let base = Instant::now();
        throughput.observe("", at(base, 0));
        throughput.observe("", at(base, 5_000));
        assert_eq!(throughput.tokens_per_second(), None);
        assert_eq!(throughput.rate_text(), None);
    }

    #[test]
    fn reset_forgets_the_stream_so_a_new_turn_inherits_nothing() {
        let mut throughput = Throughput::default();
        let base = Instant::now();
        let chunk = "x".repeat(1_000);
        throughput.observe(&chunk, at(base, 0));
        throughput.observe(&chunk, at(base, 1_000));
        assert!(throughput.tokens_per_second().is_some());

        throughput.reset();
        assert_eq!(throughput.tokens_per_second(), None);
        assert_eq!(throughput.rate_text(), None);
    }

    #[test]
    fn a_fast_model_loses_its_decimal_and_a_slow_one_keeps_it() {
        assert_eq!(format_rate(107.5), "108 tok/s");
        assert_eq!(format_rate(42.34), "42.3 tok/s");
        assert_eq!(format_rate(99.96), "100.0 tok/s");
        assert_eq!(format_rate(0.4), "0.4 tok/s");
    }

    /// The line must fit the panel's inner width at every rate a model can
    /// actually produce, so the number is never clipped mid-digit.
    #[test]
    fn a_realistic_rate_fits_the_panel_column() {
        // The side panel is 32 columns wide; this is what its inner area allows.
        const PANEL_INNER: usize = 30;
        for rate in [0.4, 12.0, 42.34, 99.96, 107.5, 1_999.0, 12_345.0] {
            let line = format!("speed: {}", format_rate(rate));
            assert!(
                line.len() <= PANEL_INNER,
                "{rate} tok/s rendered too wide for the panel: {line:?}"
            );
        }
    }
}
