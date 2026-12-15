//! D-1158: stops a response whose output degenerates into the same few characters over and over.
//!
//! Some models occasionally keep emitting `以上。終了。確認。…`, tabs, or a counter until the read
//! timeout, so one call can hang for minutes and the caller's retry starts too late. The guard
//! watches the generated text (output text and tool-call arguments) character by character and
//! reports when its character distribution has lost its diversity.
//!
//! Digits are counted separately from all other characters: a counter (`1369 1370 …`) leaves only
//! spaces among the non-digit characters, while coordinate lists (SVG paths, note tables) are
//! mostly digits and are therefore only checked against the strong limit.

use std::collections::{HashMap, VecDeque};

/// Thresholds of the guard. All values come from configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct RepetitionGuardConfig {
    /// Checking starts once this many characters have been generated.
    pub min_chars: usize,
    /// Number of most recent characters the distribution is measured over.
    pub window_chars: usize,
    /// The distribution is re-measured every this many characters.
    pub check_every_chars: usize,
    /// Stop when the entropy (bits) of the non-digit characters in the window is below this.
    pub min_entropy_bits: f64,
    /// Stop when the entropy is below this and the window holds at most `max_digit_ratio` digits.
    pub low_digit_min_entropy_bits: f64,
    /// Share of digits in the window up to which `low_digit_min_entropy_bits` applies.
    pub max_digit_ratio: f64,
    /// The window is judged only when it holds at least this many non-digit characters.
    pub min_non_digit_chars: usize,
}

/// Why the guard stopped a response.
#[derive(Debug, Clone, PartialEq)]
pub struct RepetitionStop {
    /// Characters generated when the guard fired.
    pub chars: usize,
    /// Entropy (bits) of the non-digit characters in the window.
    pub entropy_bits: f64,
    /// Share of digits in the window.
    pub digit_ratio: f64,
}

impl std::fmt::Display for RepetitionStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "output stopped as repetitive after {} chars (entropy {:.2} bits, digits {:.0}%)",
            self.chars,
            self.entropy_bits,
            self.digit_ratio * 100.0
        )
    }
}

/// Character-level state of one response.
pub struct RepetitionGuard {
    config: RepetitionGuardConfig,
    window: VecDeque<char>,
    counts: HashMap<char, usize>,
    digits: usize,
    total: usize,
}

impl RepetitionGuard {
    pub fn new(config: RepetitionGuardConfig) -> Self {
        Self {
            window: VecDeque::with_capacity(config.window_chars),
            config,
            counts: HashMap::new(),
            digits: 0,
            total: 0,
        }
    }

    /// Feeds generated text. Returns the stop reason once the output has become repetitive.
    pub fn push(&mut self, text: &str) -> Option<RepetitionStop> {
        let mut stop = None;
        for ch in text.chars() {
            self.push_char(ch);
            if stop.is_none() && self.due() {
                stop = self.check();
            }
        }
        stop
    }

    fn push_char(&mut self, ch: char) {
        self.total += 1;
        self.window.push_back(ch);
        self.count(ch, true);
        if self.window.len() > self.config.window_chars.max(1) {
            if let Some(old) = self.window.pop_front() {
                self.count(old, false);
            }
        }
    }

    fn count(&mut self, ch: char, add: bool) {
        if ch.is_ascii_digit() {
            if add {
                self.digits += 1;
            } else {
                self.digits -= 1;
            }
            return;
        }
        let n = self.counts.entry(ch).or_insert(0);
        if add {
            *n += 1;
        } else {
            *n -= 1;
            if *n == 0 {
                self.counts.remove(&ch);
            }
        }
    }

    fn due(&self) -> bool {
        self.total >= self.config.min_chars
            && self
                .total
                .is_multiple_of(self.config.check_every_chars.max(1))
    }

    fn check(&self) -> Option<RepetitionStop> {
        let others = self.window.len() - self.digits;
        let digit_ratio = self.digits as f64 / self.window.len().max(1) as f64;
        // Almost only digits in the window: a counter is already caught by its separators, and a
        // digit run (hashes, numbers) is left alone.
        if others == 0 || others < self.config.min_non_digit_chars {
            return None;
        }
        let n = others as f64;
        let entropy_bits = -self
            .counts
            .values()
            .map(|&c| {
                let p = c as f64 / n;
                p * p.log2()
            })
            .sum::<f64>();
        let repetitive = entropy_bits < self.config.min_entropy_bits
            || (digit_ratio <= self.config.max_digit_ratio
                && entropy_bits < self.config.low_digit_min_entropy_bits);
        repetitive.then_some(RepetitionStop {
            chars: self.total,
            entropy_bits,
            digit_ratio,
        })
    }
}

#[cfg(test)]
#[path = "repetition_guard_tests.rs"]
mod tests;
