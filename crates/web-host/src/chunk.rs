//! Where to cut the next chunk, and which trailing sentence is unfinished
//! (tech spec §6.2). Pure functions.

use tr_core::Cue;

pub const RATE: usize = 16_000;

/// Chunk lengths in samples.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub min: usize,
    pub target: usize,
    pub max: usize,
}

/// First chunk of a region (session start, after a seek).
pub const FIRST: Limits = Limits {
    min: 5 * RATE,
    target: 8 * RATE,
    max: 8 * RATE,
};
pub const NORMAL: Limits = Limits {
    min: 8 * RATE,
    target: 15 * RATE,
    max: 25 * RATE,
};
pub const MERGED_MAX: usize = 30 * RATE;

/// An unfinished sentence of `held` samples, to be recognised with more audio.
pub fn carried(held: usize) -> Limits {
    Limits {
        min: held.min(MERGED_MAX),
        target: (held + 5 * RATE).min(MERGED_MAX),
        max: MERGED_MAX,
    }
}

/// How many of the contiguous `samples` to recognise now; `None` = wait for
/// more. `flush` means waiting is pointless or too slow.
pub fn cut(samples: &[i16], limits: Limits, flush: bool) -> Option<usize> {
    let len = samples.len();
    if len == 0 || (!flush && len < limits.target) {
        return None;
    }
    if flush && len <= limits.max {
        return Some(len);
    }
    match pause(samples, limits.min, len.min(limits.max)) {
        Some(at) => Some(at),
        None => (len >= limits.max).then_some(limits.max),
    }
}

fn energy(part: &[i16]) -> f64 {
    part.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / part.len().max(1) as f64
}

/// If `samples` ends in sound, the last pause before it. The recogniser drops
/// a word the chunk ends inside, so the next chunk has to hear it from here.
pub fn cut_word(samples: &[i16]) -> Option<usize> {
    let len = samples.len();
    if len < 2 * RATE || energy(&samples[len - RATE / 10..]) <= energy(samples) * 0.01 {
        return None;
    }
    pause(samples, len - 3 * RATE / 2, len)
}

/// Where the sound of a cue reported at `from` really begins, looking up to
/// `to`: after a pause the aligner can stretch the first word back over it.
/// Unchanged without more than 300 ms of quiet in front, or without any sound.
pub fn onset(samples: &[i16], from: usize, to: usize) -> usize {
    const WINDOW: usize = RATE / 20;
    let to = to.min(samples.len());
    // -27 dB against the whole chunk.
    let floor = energy(samples) * 0.002;
    (from..(to + 1).saturating_sub(WINDOW))
        .step_by(RATE / 100)
        .find(|&at| energy(&samples[at..at + WINDOW]) > floor)
        .filter(|&at| at - from > 3 * RATE / 10)
        .unwrap_or(from)
}

/// Middle of the quietest 200 ms in `from..to`, if it is clearly a pause.
fn pause(samples: &[i16], from: usize, to: usize) -> Option<usize> {
    const WINDOW: usize = RATE / 5;
    const STEP: usize = RATE / 50;
    if to < from + WINDOW {
        return None;
    }
    let (mut best, mut at) = (f64::INFINITY, 0);
    for start in (from..=to - WINDOW).step_by(STEP) {
        let value = energy(&samples[start..start + WINDOW]);
        if value <= best {
            (best, at) = (value, start + WINDOW / 2);
        }
    }
    // -10 dB against the window it was chosen from.
    (best <= energy(&samples[from..to]) * 0.1).then_some(at)
}

const SENTENCE_ENDS: &str = ".!?…。！？‼⁉؟۔";
const CLOSERS: &str = "\"'”’»›」』》）〕]】〉)";

pub fn ends_sentence(text: &str) -> bool {
    text.trim_end()
        .trim_end_matches(|c| CLOSERS.contains(c))
        .ends_with(|c| SENTENCE_ENDS.contains(c))
}

/// Index of the first cue of the trailing unfinished sentence, if any.
/// Without a single terminator (unpunctuated Chinese, say) only the last cue
/// counts: holding everything would recognise every chunk twice.
pub fn unfinished(cues: &[Cue]) -> Option<usize> {
    let last = cues.len().checked_sub(1)?;
    match cues.iter().rposition(|c| ends_sentence(&c.text)) {
        Some(end) => (end < last).then_some(end + 1),
        None => Some(last),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Loud audio of `secs` seconds with 400 ms of silence at each pause.
    fn audio(secs: usize, pauses: &[f64]) -> Vec<i16> {
        let mut out: Vec<i16> = (0..secs * RATE)
            .map(|i| if i % 2 == 0 { 8000 } else { -8000 })
            .collect();
        for &p in pauses {
            let start = (p * RATE as f64) as usize;
            out[start..start + 2 * RATE / 5].fill(0);
        }
        out
    }

    fn secs(n: Option<usize>) -> Option<f64> {
        n.map(|n| n as f64 / RATE as f64)
    }

    #[test]
    fn first_chunk_cuts_at_a_pause_between_5_and_8_seconds() {
        let at = secs(cut(&audio(20, &[2.0, 6.0]), FIRST, false)).unwrap();
        assert!((6.0..6.4).contains(&at), "{at}");
        assert_eq!(cut(&audio(7, &[6.0]), FIRST, false), None);
        assert_eq!(cut(&audio(7, &[]), FIRST, true), Some(7 * RATE));
    }

    #[test]
    fn normal_chunk_cuts_at_the_quietest_point_or_at_max() {
        assert_eq!(cut(&audio(14, &[10.0]), NORMAL, false), None);
        let at = secs(cut(&audio(40, &[3.0, 12.0, 30.0]), NORMAL, false)).unwrap();
        assert!((12.0..12.4).contains(&at), "{at}");
        assert_eq!(cut(&audio(40, &[]), NORMAL, false), Some(25 * RATE));
        // No pause yet: wait for the maximum rather than cut mid-word.
        assert_eq!(cut(&audio(20, &[]), NORMAL, false), None);
        assert_eq!(cut(&audio(20, &[]), NORMAL, true), Some(20 * RATE));
    }

    #[test]
    fn a_word_cut_off_at_the_end_starts_at_the_last_pause() {
        let at = secs(cut_word(&audio(9, &[3.0, 8.0]))).unwrap();
        assert!((8.0..8.4).contains(&at), "{at}");
        // Ends quietly, or no pause near the end: nothing to redo.
        assert_eq!(cut_word(&audio(9, &[8.6])), None);
        assert_eq!(cut_word(&audio(9, &[3.0])), None);
    }

    #[test]
    fn a_cue_that_starts_in_silence_is_moved_to_the_sound() {
        let mut samples = audio(6, &[]);
        samples[..2 * RATE].fill(20);
        let at = secs(Some(onset(&samples, 160, 6 * RATE))).unwrap();
        assert!((1.95..=2.0).contains(&at), "{at}");
        // Short quiet, none, and nothing but quiet are left alone.
        assert_eq!(onset(&samples, 9 * RATE / 5, 6 * RATE), 9 * RATE / 5);
        assert_eq!(onset(&samples, 3 * RATE, 6 * RATE), 3 * RATE);
        assert_eq!(onset(&samples, 160, RATE), 160);
    }

    #[test]
    fn carried_chunk_only_grows_and_stops_at_30_seconds() {
        let held = carried(10 * RATE);
        assert_eq!(cut(&audio(12, &[5.0]), held, false), None);
        let at = secs(cut(&audio(40, &[5.0, 22.0]), held, false)).unwrap();
        assert!((22.0..22.4).contains(&at), "{at}");
        assert_eq!(cut(&audio(60, &[]), held, false), Some(30 * RATE));
    }

    #[test]
    fn unfinished_sentence_starts_after_the_last_terminator() {
        let cues = |texts: &[&str]| -> Vec<Cue> {
            texts
                .iter()
                .map(|t| Cue {
                    start_ms: 0,
                    end_ms: 1,
                    text: (*t).into(),
                    translation: None,
                })
                .collect()
        };
        assert_eq!(unfinished(&cues(&["One.", "Two and", "a half"])), Some(1));
        assert_eq!(unfinished(&cues(&["One.", "「二。」"])), None);
        assert_eq!(unfinished(&cues(&["no end"])), Some(0));
        assert_eq!(unfinished(&cues(&["no", "punctuation"])), Some(1));
        assert_eq!(unfinished(&[]), None);
    }
}
