//! Subtitle parsing (crispasr `cohere_v2` `-ojf` JSON → cues) and rendering
//! (cues → SRT / WebVTT / plain text).
//!
//! The parser accepts the crispasr output shape plus compatible variants so
//! tool updates and cached recognition files keep working:
//!
//! * root: a bare `[segment, ...]` array, an object with a `transcription`
//!   or `segments` array (the shape crispasr writes), or a single segment
//!   object;
//! * segment times: `offsets {from, to}` in milliseconds, `timestamps
//!   {from, to}` as `"HH:MM:SS,mmm"` strings, or `start`/`end` in seconds;
//! * word times: `offsets {from, to}` milliseconds, `t0`/`t1` centiseconds,
//!   or `start`/`end` seconds; `words` entries may also be plain strings
//!   without timing;
//! * when `words` is absent, `tokens` (sentencepiece pieces with `▁`
//!   markers and `<0xNN>` byte fallback) rebuild the text, and carry timing
//!   when the backend provides it.
//!
//! Long utterances are cut into readable cues at sentence boundaries, clause
//! breaks and real word silences, capped by duration and display width.
//! Cues never overlap, never carry empty text and always span a positive
//! time range; segments without word timing are split proportionally across
//! their own time range.

use crate::{Cue, Format, Mode};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

// ---- readability tuning ----------------------------------------------------

/// Maximum cue display time (standard subtitle duration).
const MAX_CUE_MS: u64 = 7000;
/// Maximum cue width: two lines of 42 columns (CJK characters count as 2).
const MAX_CUE_WIDTH: usize = 84;
/// A silence at least this long between words starts a new cue.
const PAUSE_MS: u64 = 700;
/// Very short cues are stretched into the following gap when possible.
const MIN_DISPLAY_MS: u64 = 120;

const SENTENCE_ENDS: &str = ".!?…。！？‼⁉؟۔";
const CLAUSE_ENDS: &str = ",;:、，；：—–·،؛";
/// Trailing quotes/brackets to look past when finding terminal punctuation.
const CLOSERS: &str = "\"'”’»›」』》）〕]】〉";
/// Punctuation that attaches to the preceding word when joining.
const JOIN_TIGHT_HEAD: &str = ".,;:!?…·%‰°)]}、，；：！？）】》」』〉»›";

// ---- public API ------------------------------------------------------------

/// Parse crispasr `-ojf` JSON (or a compatible segment shape) into cues.
pub fn parse_asr(json: &str) -> Result<Vec<Cue>> {
    let root: Value =
        serde_json::from_str(json.trim_start_matches('\u{feff}')).context("ASR JSON 解析失败")?;
    let raw = collect_raw_segments(&root)?;
    let segs = build_segments(raw);
    let mut cues: Vec<Cue> = Vec::new();
    for seg in &segs {
        match &seg.words {
            Some(words) if !words.is_empty() => cues.extend(split_timed(words)),
            _ => cues.extend(split_proportional(seg)),
        }
    }
    Ok(finalize(cues))
}

/// In Chinese and Japanese audio crispasr splits Latin words into pieces
/// ("Fr", "ame") while the segment text has them whole. Merge pieces that the
/// text does not separate, before [`parse_asr`]. A segment whose words do not
/// line up with its text is left as it is.
pub(crate) fn merge_word_pieces(json: &str) -> String {
    let Ok(mut root) = serde_json::from_str::<Value>(json.trim_start_matches('\u{feff}')) else {
        return json.to_owned();
    };
    if let Some(segments) = root["transcription"].as_array_mut() {
        for segment in segments {
            let Some(text) = segment["text"].as_str().map(str::to_owned) else {
                continue;
            };
            if let Some(words) = segment.get_mut("words").and_then(Value::as_array_mut)
                && let Some(merged) = merged_words(&text, words)
            {
                *words = merged;
            }
        }
    }
    root.to_string()
}

fn merged_words(text: &str, words: &[Value]) -> Option<Vec<Value>> {
    let mut rest = text;
    let mut out: Vec<Value> = Vec::with_capacity(words.len());
    for word in words {
        let piece = word["text"].as_str()?.trim();
        let spaced = rest.starts_with(char::is_whitespace);
        rest = rest.trim_start().strip_prefix(piece)?;
        // Punctuation stays a separate entry: cue splitting looks at it.
        let glued = !spaced
            && out
                .last()
                .and_then(|w| w["text"].as_str())
                .is_some_and(|prev| {
                    prev.trim().chars().next_back().is_some_and(|c| {
                        !is_tight(c) && !SENTENCE_ENDS.contains(c) && !CLAUSE_ENDS.contains(c)
                    })
                })
            && piece
                .chars()
                .next()
                .is_some_and(|c| !is_tight(c) && !JOIN_TIGHT_HEAD.contains(c));
        match out.last_mut() {
            Some(prev) if glued => {
                prev["text"] = format!("{}{piece}", prev["text"].as_str()?.trim()).into();
                // crispasr gives both forms of the end time.
                if let Some(to) = word["offsets"].get("to") {
                    prev["offsets"]["to"] = to.clone();
                }
                if let Some(t1) = word.get("t1") {
                    prev["t1"] = t1.clone();
                }
            }
            _ => out.push(word.clone()),
        }
    }
    Some(out)
}

/// Render cues as SRT / WebVTT / TXT in the requested language mode.
///
/// Bilingual output shows the original line first and the translation line
/// second. `Translated` and `Bilingual` modes are strict: any cue whose
/// translation is missing or blank fails the whole render instead of
/// silently producing broken output.
pub fn render(cues: &[Cue], mode: Mode, format: Format) -> Result<String> {
    if mode != Mode::Original {
        for (i, c) in cues.iter().enumerate() {
            let missing = c
                .translation
                .as_deref()
                .map(|t| t.trim().is_empty())
                .unwrap_or(true);
            if missing {
                bail!(
                    "第 {} 条字幕（{} → {}）缺少翻译，无法生成{}字幕",
                    i + 1,
                    fmt_srt_time(c.start_ms),
                    fmt_srt_time(c.end_ms),
                    match mode {
                        Mode::Translated => "译文",
                        _ => "双语",
                    }
                );
            }
        }
    }

    let mut blocks: Vec<String> = Vec::with_capacity(cues.len());
    let mut index = 0u64;
    for c in cues {
        let text = one_line(&c.text);
        let translation = c.translation.as_deref().map(one_line);
        let (first, second) = match mode {
            Mode::Original => (text, None),
            Mode::Translated => (translation.unwrap_or_default(), None),
            Mode::Bilingual => (text, translation),
        };
        if first.is_empty() {
            continue;
        }
        let (start, end) = display_times(c);
        let mut block = String::new();
        match format {
            Format::Srt => {
                index += 1;
                block.push_str(&format!(
                    "{index}\n{} --> {}\n",
                    fmt_srt_time(start),
                    fmt_srt_time(end)
                ));
            }
            Format::Vtt => {
                block.push_str(&format!(
                    "{} --> {}\n",
                    fmt_vtt_time(start),
                    fmt_vtt_time(end)
                ));
            }
            Format::Txt => {}
        }
        block.push_str(&first);
        if let Some(second) = second.filter(|s| !s.is_empty()) {
            block.push('\n');
            block.push_str(&second);
        }
        blocks.push(block);
    }

    let mut out = String::new();
    if format == Format::Vtt {
        out.push_str("WEBVTT\n\n");
    }
    if !blocks.is_empty() {
        out.push_str(&blocks.join("\n\n"));
        out.push('\n');
    }
    Ok(out)
}

// ---- internal types ---------------------------------------------------------

#[derive(Debug)]
struct Word {
    start: u64,
    end: u64,
    text: String,
}

#[derive(Debug)]
struct Seg {
    start: u64,
    end: u64,
    text: String,
    words: Option<Vec<Word>>,
}

#[derive(Debug)]
struct RawSeg {
    start: Option<u64>,
    end: Option<u64>,
    text: Option<String>,
    words: Option<Vec<Word>>,
}

// ---- parsing pipeline -------------------------------------------------------

fn collect_raw_segments(root: &Value) -> Result<Vec<RawSeg>> {
    let items: Vec<&Value> = match root {
        Value::Array(a) => a.iter().collect(),
        Value::Object(o) => {
            if let Some(a) = o
                .get("transcription")
                .or_else(|| o.get("segments"))
                .and_then(Value::as_array)
            {
                a.iter().collect()
            } else if o.contains_key("text") || o.contains_key("words") || o.contains_key("tokens")
            {
                vec![root]
            } else {
                bail!(
                    "ASR JSON 结构无法识别：顶层应为段落数组，或包含 transcription/segments 数组的对象"
                );
            }
        }
        _ => bail!("ASR JSON 顶层不是数组或对象"),
    };
    let mut out = Vec::with_capacity(items.len());
    for item in &items {
        if let Some(raw) = raw_from_value(item) {
            out.push(raw);
        }
    }
    if out.is_empty() && !items.is_empty() {
        bail!(
            "ASR JSON 包含 {} 个段落，但没有可用的文本或词时间信息",
            items.len()
        );
    }
    Ok(out)
}

fn raw_from_value(v: &Value) -> Option<RawSeg> {
    let o = v.as_object()?;
    let direct = o
        .get("text")
        .and_then(Value::as_str)
        .map(clean_text)
        .filter(|t| !t.is_empty());
    let (from_words, words) = extract_words(v);
    let text = direct.or(from_words).filter(|t| !t.is_empty());
    if text.is_none() && words.is_none() {
        return None;
    }
    let (start, end) = match seg_bounds(v) {
        Some((a, b)) => (Some(a), Some(b)),
        None => (None, None),
    };
    Some(RawSeg {
        start,
        end,
        text,
        words,
    })
}

/// Extract `words`: timed entries become words (untimed entries inherit the
/// previous end), fully untimed lists are joined into fallback text.
fn extract_words(v: &Value) -> (Option<String>, Option<Vec<Word>>) {
    if let Some(arr) = v.get("words").and_then(Value::as_array)
        && !arr.is_empty()
    {
        let mut pending: Vec<(String, Option<(u64, u64)>)> = Vec::with_capacity(arr.len());
        for item in arr {
            let (raw, obj): (&str, Option<&Map<String, Value>>) = match item {
                Value::String(s) => (s.as_str(), None),
                Value::Object(o) => match first_str(o, &["text", "word", "token"]) {
                    Some(s) => (s, Some(o)),
                    None => continue,
                },
                _ => continue,
            };
            let text = clean_word(raw);
            if text.is_empty() {
                continue;
            }
            pending.push((text, obj.and_then(word_bounds)));
        }
        if !pending.is_empty() {
            if pending.iter().any(|(_, b)| b.is_some()) {
                return (None, Some(fill_word_gaps(pending)));
            }
            let texts: Vec<&str> = pending.iter().map(|(t, _)| t.as_str()).collect();
            return (Some(join_words(texts)), None);
        }
    }
    extract_tokens(v)
}

/// Extract `tokens` (crispasr sentencepiece output): pieces with timing are
/// grouped into words, untimed pieces are joined into fallback text.
fn extract_tokens(v: &Value) -> (Option<String>, Option<Vec<Word>>) {
    let Some(arr) = v.get("tokens").and_then(Value::as_array) else {
        return (None, None);
    };
    let mut entries: Vec<(String, Option<(u64, u64)>)> = Vec::with_capacity(arr.len());
    for item in arr {
        let (raw, obj): (&str, Option<&Map<String, Value>>) = match item {
            Value::String(s) => (s.as_str(), None),
            Value::Object(o) => match first_str(o, &["text", "word", "token"]) {
                Some(s) => (s, Some(o)),
                None => continue,
            },
            _ => continue,
        };
        if is_special_token(raw) {
            continue;
        }
        let text = strip_special_tokens(raw);
        if text.trim_matches('▁').trim().is_empty() {
            continue;
        }
        entries.push((text, obj.and_then(word_bounds)));
    }
    let entries = merge_byte_entries(entries);
    if entries.is_empty() {
        return (None, None);
    }
    if entries.iter().any(|(_, b)| b.is_some()) {
        (None, Some(group_token_words(entries)))
    } else {
        let texts: Vec<&str> = entries.iter().map(|(t, _)| t.as_str()).collect();
        (Some(join_tokens(&texts)), None)
    }
}

fn fill_word_gaps(mut pending: Vec<(String, Option<(u64, u64)>)>) -> Vec<Word> {
    let first_start = pending.iter().find_map(|(_, b)| *b).map_or(0, |(s, _)| s);
    let mut last_end = first_start;
    for (_, b) in pending.iter_mut() {
        match *b {
            Some((_, e)) => last_end = e,
            None => *b = Some((last_end, last_end)),
        }
    }
    pending
        .into_iter()
        .map(|(text, b)| {
            let (start, end) = b.unwrap_or((0, 0));
            Word { start, end, text }
        })
        .collect()
}

/// Group sentencepiece pieces into words: a `▁` marker starts a new word,
/// bare pieces continue the previous one (extending its end time).
fn group_token_words(entries: Vec<(String, Option<(u64, u64)>)>) -> Vec<Word> {
    let sp = entries.iter().any(|(t, _)| t.starts_with('▁'));
    let mut words: Vec<Word> = Vec::new();
    for (raw, bounds) in entries {
        let marker = raw.starts_with('▁');
        let body = raw
            .strip_prefix('▁')
            .unwrap_or(raw.as_str())
            .trim()
            .to_string();
        if body.is_empty() {
            continue;
        }
        if marker || words.is_empty() || !sp {
            let last_end = words.last().map_or(0, |w| w.end);
            let (start, end) = bounds.unwrap_or((last_end, last_end));
            words.push(Word {
                start,
                end,
                text: body,
            });
        } else if let Some(w) = words.last_mut() {
            w.text.push_str(&body);
            if let Some((_, e)) = bounds {
                w.end = w.end.max(e);
            }
        }
    }
    words
}

/// Merge runs of `<0xNN>` byte-fallback tokens into the characters they
/// encode (lossy UTF-8 decode; merged entries carry no timing).
fn merge_byte_entries(
    entries: Vec<(String, Option<(u64, u64)>)>,
) -> Vec<(String, Option<(u64, u64)>)> {
    let mut out: Vec<(String, Option<(u64, u64)>)> = Vec::with_capacity(entries.len());
    let mut bytes: Vec<u8> = Vec::new();
    for (text, bounds) in entries {
        if let Some(b) = parse_byte_token(&text) {
            bytes.push(b);
            continue;
        }
        if !bytes.is_empty() {
            out.push((String::from_utf8_lossy(&bytes).into_owned(), None));
            bytes.clear();
        }
        out.push((text, bounds));
    }
    if !bytes.is_empty() {
        out.push((String::from_utf8_lossy(&bytes).into_owned(), None));
    }
    out
}

fn parse_byte_token(text: &str) -> Option<u8> {
    if text.len() != 6 || !text.starts_with("<0x") || !text.ends_with('>') {
        return None;
    }
    u8::from_str_radix(&text[3..5], 16).ok()
}

// ---- time extraction --------------------------------------------------------

/// Segment bounds: `offsets {from, to}` milliseconds first (crispasr), then
/// `timestamps {from, to}` strings, then `start`/`end` seconds.
fn seg_bounds(v: &Value) -> Option<(u64, u64)> {
    let o = v.as_object()?;
    if let Some((a, b)) = o.get("offsets").and_then(offsets_pair)
        && b > a
    {
        return Some((a, b));
    }
    if let Some(ts) = o.get("timestamps").and_then(Value::as_object) {
        let a = ts
            .get("from")
            .and_then(Value::as_str)
            .and_then(parse_ts_string);
        let b = ts
            .get("to")
            .and_then(Value::as_str)
            .and_then(parse_ts_string);
        if let (Some(a), Some(b)) = (a, b)
            && b > a
        {
            return Some((a, b));
        }
    }
    if let Some(pair) = sec_pair(o.get("start"), o.get("end")) {
        return Some(pair);
    }
    ms_pair(o.get("start_ms"), o.get("end_ms"))
}

/// Word bounds: `offsets` milliseconds (crispasr), `t0`/`t1` centiseconds,
/// `start`/`end` seconds, `start_ms`/`end_ms`. Zero-duration pairs are kept
/// and repaired later; negative ones are invalid.
fn word_bounds(o: &Map<String, Value>) -> Option<(u64, u64)> {
    if let Some(pair) = o.get("offsets").and_then(offsets_pair) {
        return Some(pair);
    }
    if let (Some(t0), Some(t1)) = (
        o.get("t0").and_then(Value::as_f64),
        o.get("t1").and_then(Value::as_f64),
    ) && t0 >= 0.0
        && t1 >= t0
    {
        return Some((cs_to_ms(t0), cs_to_ms(t1)));
    }
    if let (Some(a), Some(b)) = (
        o.get("start").and_then(Value::as_f64),
        o.get("end").and_then(Value::as_f64),
    ) && a >= 0.0
        && b >= a
    {
        return Some((sec_to_ms(a), sec_to_ms(b)));
    }
    if let (Some(a), Some(b)) = (
        o.get("start_ms").and_then(Value::as_f64),
        o.get("end_ms").and_then(Value::as_f64),
    ) && a >= 0.0
        && b >= a
    {
        return Some((ms_round(a), ms_round(b)));
    }
    None
}

fn offsets_pair(off: &Value) -> Option<(u64, u64)> {
    let o = off.as_object()?;
    let a = o.get("from").and_then(Value::as_f64)?;
    let b = o.get("to").and_then(Value::as_f64)?;
    if a < 0.0 || b < a {
        return None;
    }
    Some((ms_round(a), ms_round(b)))
}

fn sec_pair(a: Option<&Value>, b: Option<&Value>) -> Option<(u64, u64)> {
    let a = a.and_then(Value::as_f64)?;
    let b = b.and_then(Value::as_f64)?;
    if a < 0.0 || b <= a {
        return None;
    }
    Some((sec_to_ms(a), sec_to_ms(b)))
}

fn ms_pair(a: Option<&Value>, b: Option<&Value>) -> Option<(u64, u64)> {
    let a = a.and_then(Value::as_f64)?;
    let b = b.and_then(Value::as_f64)?;
    if a < 0.0 || b <= a {
        return None;
    }
    Some((ms_round(a), ms_round(b)))
}

fn ms_round(f: f64) -> u64 {
    f.max(0.0).round() as u64
}
fn cs_to_ms(f: f64) -> u64 {
    ms_round(f * 10.0)
}
fn sec_to_ms(f: f64) -> u64 {
    ms_round(f * 1000.0)
}

/// Parse `"HH:MM:SS,mmm"` / `"MM:SS.mmm"` style timestamp strings.
fn parse_ts_string(s: &str) -> Option<u64> {
    let s = s.trim();
    let (main, frac) = match s.rfind([',', '.']) {
        Some(i) => s.split_at(i),
        None => (s, ""),
    };
    let mut total: u64 = 0;
    for part in main.split(':') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        total = total
            .checked_mul(60)?
            .checked_add(part.parse::<u64>().ok()?)?;
    }
    let ms = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().skip(1).take(3).collect();
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let mut padded = digits;
        while padded.len() < 3 {
            padded.push('0');
        }
        padded.parse::<u64>().ok()?
    };
    total.checked_mul(1000)?.checked_add(ms)
}

// ---- segment construction ---------------------------------------------------

fn build_segments(raw: Vec<RawSeg>) -> Vec<Seg> {
    // (text, words, start, end) with text resolved from words when missing.
    let mut prep = Vec::with_capacity(raw.len());
    for r in raw {
        let words = r.words;
        let text = match r.text {
            Some(t) => t,
            None => {
                let Some(ws) = &words else { continue };
                let t = join_words(ws.iter().map(|w| w.text.as_str()));
                if t.is_empty() {
                    continue;
                }
                t
            }
        };
        prep.push((text, words, r.start, r.end));
    }

    // First known start after each segment, for bounds repair.
    let mut next_known: Vec<Option<u64>> = vec![None; prep.len()];
    let mut running: Option<u64> = None;
    for i in (0..prep.len()).rev() {
        next_known[i] = running;
        if let Some(s) = prep[i].2 {
            running = Some(s);
        }
    }

    let mut segs: Vec<Seg> = Vec::with_capacity(prep.len());
    let mut cursor: u64 = 0;
    for (i, (text, mut words, start_opt, end_opt)) in prep.into_iter().enumerate() {
        let mut start = start_opt.unwrap_or(cursor);
        if start_opt.is_none()
            && let Some(first) = words.as_ref().and_then(|ws| ws.first())
        {
            start = start.min(first.start);
        }
        start = start.max(cursor);
        let mut end = match end_opt {
            Some(e) if e > start => e,
            _ => next_known[i]
                .filter(|s| *s > start)
                .unwrap_or_else(|| start + est_ms(&text)),
        };
        if end <= start {
            end = start + est_ms(&text);
        }
        // Real word timings may extend a short or fabricated segment.
        if let Some(ws) = words.as_ref()
            && let Some(mx) = ws.iter().map(|w| w.end.max(w.start)).max()
        {
            end = end.max(mx);
        }
        if let Some(ws) = words.as_mut() {
            sanitize_words(ws, start, end);
        }
        segs.push(Seg {
            start,
            end,
            text,
            words,
        });
        cursor = end;
    }
    segs
}

/// Clamp words into the segment, force strictly increasing times and give
/// zero-duration words the time up to the next word (or segment end).
fn sanitize_words(words: &mut [Word], seg_start: u64, seg_end: u64) {
    let raw_starts: Vec<u64> = words.iter().map(|w| w.start).collect();
    let mut prev_end = seg_start;
    for (i, word) in words.iter_mut().enumerate() {
        let raw_next = raw_starts.get(i + 1).copied().unwrap_or(u64::MAX);
        let start = word.start.max(prev_end).clamp(seg_start, seg_end);
        let mut end = word.end.max(start);
        if end > seg_end {
            end = seg_end;
        }
        if end <= start {
            end = raw_next.min(seg_end).max(start + 1);
        }
        word.start = start;
        word.end = end;
        prev_end = end;
    }
}

// ---- cue segmentation -------------------------------------------------------

/// Split timed words into cues at sentence ends, clause breaks (once a cue
/// is half full), silences, and duration/width limits.
fn split_timed(words: &[Word]) -> Vec<Cue> {
    let mut cues: Vec<Cue> = Vec::new();
    let mut cur: Vec<&Word> = Vec::new();
    let mut cur_width = 0usize;
    for w in words {
        if let Some(prev) = cur.last().copied() {
            let pause = w.start.saturating_sub(prev.end);
            let projected_dur = w.end.saturating_sub(cur[0].start);
            let space = usize::from(needs_space(&prev.text, &w.text));
            let split = ends_sentence(&prev.text)
                || (ends_clause(&prev.text) && cur_width >= MAX_CUE_WIDTH / 2)
                || pause >= PAUSE_MS
                || cur_width + space + text_width(&w.text) > MAX_CUE_WIDTH
                || projected_dur > MAX_CUE_MS;
            if split {
                flush_words(&mut cur, &mut cues);
                cur_width = 0;
            } else {
                cur_width += space;
            }
        }
        cur_width += text_width(&w.text);
        cur.push(w);
    }
    flush_words(&mut cur, &mut cues);
    cues
}

fn flush_words(cur: &mut Vec<&Word>, cues: &mut Vec<Cue>) {
    if cur.is_empty() {
        return;
    }
    let text = join_words(cur.iter().map(|w| w.text.as_str()));
    let start = cur[0].start;
    let end = cur[cur.len() - 1].end;
    cur.clear();
    if text.is_empty() {
        return;
    }
    cues.push(Cue {
        start_ms: start,
        end_ms: end,
        text,
        translation: None,
    });
}

/// Split segment text proportionally across `[start, end]` when no word
/// timing exists: units are latin words / CJK characters, boundaries are
/// weighted by display width, and the same readability rules apply.
fn split_proportional(seg: &Seg) -> Vec<Cue> {
    let units = split_units(&seg.text);
    if units.is_empty() {
        return Vec::new();
    }
    let widths: Vec<usize> = units.iter().map(|u| text_width(u)).collect();
    let total = widths.iter().sum::<usize>().max(1);
    let dur = (seg.end - seg.start).max(1) as f64;
    let mut bounds: Vec<u64> = Vec::with_capacity(units.len() + 1);
    bounds.push(seg.start);
    let mut cum = 0.0f64;
    for w in &widths {
        cum += *w as f64;
        bounds.push(seg.start + ((cum / total as f64) * dur).round() as u64);
    }
    for i in 1..bounds.len() {
        if bounds[i] <= bounds[i - 1] {
            bounds[i] = bounds[i - 1] + 1;
        }
    }

    let mut cues: Vec<Cue> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut cur_width = 0usize;
    for i in 0..units.len() {
        if let Some(&prev) = cur.last() {
            let cue_start = bounds[cur[0]];
            let projected_dur = bounds[i + 1].saturating_sub(cue_start);
            let space = usize::from(needs_space(&units[prev], &units[i]));
            let split = ends_sentence(&units[prev])
                || (ends_clause(&units[prev]) && cur_width >= MAX_CUE_WIDTH / 2)
                || cur_width + space + widths[i] > MAX_CUE_WIDTH
                || projected_dur > MAX_CUE_MS;
            if split {
                flush_units(&units, &bounds, &mut cur, &mut cues);
                cur_width = 0;
            } else {
                cur_width += space;
            }
        }
        cur.push(i);
        cur_width += widths[i];
    }
    flush_units(&units, &bounds, &mut cur, &mut cues);
    cues
}

fn flush_units(units: &[String], bounds: &[u64], cur: &mut Vec<usize>, cues: &mut Vec<Cue>) {
    if cur.is_empty() {
        return;
    }
    let text = join_words(cur.iter().map(|&i| units[i].as_str()));
    let start = bounds[cur[0]];
    let end = bounds[cur[cur.len() - 1] + 1];
    cur.clear();
    if text.is_empty() {
        return;
    }
    cues.push(Cue {
        start_ms: start,
        end_ms: end,
        text,
        translation: None,
    });
}

/// Drop empty cues, then repair the timeline: starts are pushed past the
/// previous end (no overlaps), zero/negative spans get a minimal positive
/// duration, and ultra-short cues borrow up to `MIN_DISPLAY_MS` of the
/// following gap without ever crossing into the next cue.
fn finalize(mut cues: Vec<Cue>) -> Vec<Cue> {
    cues.retain(|c| !c.text.trim().is_empty());
    let mut prev_end = 0u64;
    for i in 0..cues.len() {
        let next_start = cues.get(i + 1).map(|c| c.start_ms).unwrap_or(u64::MAX);
        let start = cues[i].start_ms.max(prev_end);
        let mut end = cues[i].end_ms.max(start + 1);
        let wanted = (start + MIN_DISPLAY_MS).max(end);
        end = wanted.min(next_start.max(start + 1));
        if end <= start {
            end = start + 1;
        }
        cues[i].start_ms = start;
        cues[i].end_ms = end;
        prev_end = end;
    }
    cues
}

// ---- render helpers ---------------------------------------------------------

fn display_times(c: &Cue) -> (u64, u64) {
    let start = c.start_ms;
    let end = if c.end_ms > start {
        c.end_ms
    } else {
        start + 1
    };
    (start, end)
}

/// Collapse all whitespace (including newlines from translations) into
/// single spaces: one display line per cue per language.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<&str>>().join(" ")
}

fn fmt_srt_time(ms: u64) -> String {
    let (h, m, s, mil) = split_time(ms);
    format!("{h:02}:{m:02}:{s:02},{mil:03}")
}

fn fmt_vtt_time(ms: u64) -> String {
    let (h, m, s, mil) = split_time(ms);
    format!("{h:02}:{m:02}:{s:02}.{mil:03}")
}

fn split_time(ms: u64) -> (u64, u64, u64, u64) {
    (
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1_000) % 60,
        ms % 1_000,
    )
}

// ---- text utilities ---------------------------------------------------------

fn clean_word(s: &str) -> String {
    strip_special_tokens(s).replace('▁', " ").trim().to_string()
}

fn clean_text(s: &str) -> String {
    let stripped = strip_special_tokens(s).replace('▁', " ");
    let mut out = String::with_capacity(stripped.len());
    let mut space = false;
    for c in stripped.chars() {
        if c.is_whitespace() {
            if !out.is_empty() {
                space = true;
            }
        } else {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(c);
        }
    }
    out
}

fn is_special_token(t: &str) -> bool {
    t.len() >= 3 && t.starts_with("<|") && t.ends_with("|>")
}

/// Remove whisper-style `<|...|>` markers from a string.
fn strip_special_tokens(s: &str) -> String {
    if !s.contains("<|") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("<|") {
        let after = &rest[i + 2..];
        match after.find("|>") {
            Some(j) => {
                out.push_str(&rest[..i]);
                rest = &rest[i + 2 + j + 2..];
            }
            None => {
                out.push_str(&rest[..i + 1]);
                rest = &rest[i + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn first_str<'a>(o: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| o.get(*k).and_then(Value::as_str))
}

/// Join word texts, spacing only where the script needs it: no space around
/// Chinese, Japanese or Thai characters and none before attaching punctuation.
fn join_words<'a, I: IntoIterator<Item = &'a str>>(parts: I) -> String {
    let mut out = String::new();
    for p in parts {
        let p = p.trim();
        if p.is_empty() {
            continue;
        }
        if !out.is_empty() && needs_space(&out, p) {
            out.push(' ');
        }
        out.push_str(p);
    }
    out
}

/// Join sentencepiece token texts: `▁` marks a space (dropped before CJK),
/// bare pieces attach to the previous word; without any markers, fall back
/// to normal word spacing.
fn join_tokens(texts: &[&str]) -> String {
    let sp = texts.iter().any(|t| t.starts_with('▁'));
    let mut out = String::new();
    for t in texts {
        let body = t.strip_prefix('▁').unwrap_or(t);
        if body.is_empty() {
            continue;
        }
        if !out.is_empty() {
            if sp && t.starts_with('▁') {
                if !body.chars().next().is_some_and(is_tight) {
                    out.push(' ');
                }
            } else if !sp && needs_space(&out, body) {
                out.push(' ');
            }
        }
        out.push_str(body);
    }
    out
}

fn needs_space(prev: &str, next: &str) -> bool {
    let (Some(pc), Some(nc)) = (prev.chars().next_back(), next.chars().next()) else {
        return false;
    };
    !(is_tight(pc) || is_tight(nc) || JOIN_TIGHT_HEAD.contains(nc))
}

/// Split text into timing units: space-separated words (punctuation attached)
/// and single Chinese/Japanese characters.
fn split_units(text: &str) -> Vec<String> {
    let mut units: Vec<String> = Vec::new();
    let mut latin = String::new();
    for c in text.chars() {
        if c.is_whitespace() {
            if !latin.is_empty() {
                units.push(std::mem::take(&mut latin));
            }
        } else if is_wide(c) && !is_hangul(c) {
            if !latin.is_empty() {
                units.push(std::mem::take(&mut latin));
            }
            units.push(c.to_string());
        } else {
            latin.push(c);
        }
    }
    if !latin.is_empty() {
        units.push(latin);
    }
    units
}

fn ends_sentence(s: &str) -> bool {
    ends_with_any(s, SENTENCE_ENDS)
}

fn ends_clause(s: &str) -> bool {
    ends_sentence(s) || ends_with_any(s, CLAUSE_ENDS)
}

fn ends_with_any(s: &str, set: &str) -> bool {
    let mut t = s.trim_end();
    loop {
        match t.chars().next_back() {
            Some(c) if CLOSERS.contains(c) => t = &t[..t.len() - c.len_utf8()],
            Some(c) => return set.contains(c),
            None => return false,
        }
    }
}

fn text_width(s: &str) -> usize {
    s.chars().map(|c| if is_wide(c) { 2 } else { 1 }).sum()
}

/// Plausible duration for a segment without usable bounds.
fn est_ms(text: &str) -> u64 {
    (text_width(text) as u64 * 65 + 400).clamp(700, 7000)
}

/// East Asian characters and fullwidth punctuation: two columns wide.
fn is_wide(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
    )
}

/// Korean is wide like CJK but separates words with spaces.
fn is_hangul(c: char) -> bool {
    matches!(c as u32, 0x1100..=0x11FF | 0x3131..=0x318E | 0xA960..=0xA97F | 0xAC00..=0xD7FF)
}

/// Scripts written without inter-word spaces (Chinese, Japanese and Thai).
fn is_tight(c: char) -> bool {
    let u = c as u32;
    (is_wide(c) && !is_hangul(c)) || (0x0E00..=0x0E7F).contains(&u)
}

// ---- tests ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start: u64, end: u64, text: &str, translation: Option<&str>) -> Cue {
        Cue {
            start_ms: start,
            end_ms: end,
            text: text.to_string(),
            translation: translation.map(str::to_string),
        }
    }

    fn assert_valid(cues: &[Cue]) {
        for (i, c) in cues.iter().enumerate() {
            assert!(!c.text.trim().is_empty(), "cue {i} has empty text");
            assert!(
                c.end_ms > c.start_ms,
                "cue {i} has non-positive duration {}..{}",
                c.start_ms,
                c.end_ms
            );
            if i > 0 {
                assert!(
                    cues[i - 1].end_ms <= c.start_ms,
                    "cue {i} overlaps its predecessor"
                );
            }
        }
    }

    fn asr(text: &str, pieces: &[&str]) -> String {
        let words: Vec<Value> = pieces
            .iter()
            .enumerate()
            .map(|(i, p)| {
                serde_json::json!({"text": p, "offsets": {"from": i * 100, "to": i * 100 + 100}})
            })
            .collect();
        serde_json::json!({"transcription": [{
            "text": text, "offsets": {"from": 0, "to": pieces.len() * 100}, "words": words,
        }]})
        .to_string()
    }

    fn merged(text: &str, pieces: &[&str]) -> Vec<Cue> {
        parse_asr(&merge_word_pieces(&asr(text, pieces))).unwrap()
    }

    #[test]
    fn latin_word_pieces_are_merged_where_the_text_has_no_space() {
        assert_eq!(
            merged("I'm from Frame.", &["I'", "m", "from", "Fr", "ame", "."]),
            [cue(0, 600, "I'm from Frame.", None)]
        );
        // Chinese characters stay separate units; only the Latin word joins.
        let text = "还有阿斯卡伦Logos不再说";
        let pieces = [
            "还", "有", "阿", "斯", "卡", "伦", "L", "og", "os", "不", "再", "说",
        ];
        assert_eq!(merged(text, &pieces)[0].text, text);
        let json = merge_word_pieces(&asr(text, &pieces));
        let root: Value = serde_json::from_str(&json).unwrap();
        let words = root["transcription"][0]["words"].as_array().unwrap();
        assert_eq!(words.len(), 10);
        assert_eq!(words[6]["text"], "Logos");
        assert_eq!(
            words[6]["offsets"],
            serde_json::json!({"from": 600, "to": 900})
        );
    }

    #[test]
    fn words_stay_apart_when_spaced_or_not_matching_the_text() {
        assert_eq!(
            merged("살인의 추억을", &["살인의", "추억을"])[0].text,
            "살인의 추억을"
        );
        let json = asr("Frame.", &["Fr", "om", "."]);
        assert_eq!(
            serde_json::from_str::<Value>(&merge_word_pieces(&json)).unwrap(),
            serde_json::from_str::<Value>(&json).unwrap()
        );
    }

    #[test]
    fn fixture_en_splits_sentences_into_readable_cues() {
        let cues = parse_asr(include_str!("../tests/fixtures/en.json")).unwrap();
        assert_valid(&cues);
        assert_eq!(
            cues,
            vec![
                cue(20, 1300, "Welcome to the mountains.", None),
                cue(
                    1510,
                    4370,
                    "Today, we are going to explore a beautiful lake.",
                    None
                ),
                cue(4570, 6320, "Please remember to bring some water.", None),
            ]
        );
    }

    #[test]
    fn fixture_zh_keeps_text_and_boundaries_without_spaces() {
        let cues = parse_asr(include_str!("../tests/fixtures/zh.json")).unwrap();
        assert_valid(&cues);
        assert_eq!(
            cues,
            vec![
                cue(0, 2560, "大家好,欢迎来到上海。", None),
                cue(2720, 5600, "今天我们要一起去参观博物馆。", None),
            ]
        );
    }

    #[test]
    fn fixture_ja_keeps_text_and_boundaries_without_spaces() {
        let cues = parse_asr(include_str!("../tests/fixtures/ja.json")).unwrap();
        assert_valid(&cues);
        assert_eq!(
            cues,
            vec![
                cue(80, 880, "こんにちは。", None),
                cue(1120, 4880, "今日は東京の美しい公園を紹介します。", None),
            ]
        );
    }

    #[test]
    fn seconds_segments_with_timed_words() {
        let json = r#"[
            {"start": 0.0, "end": 8.0, "text": " This is a test. Another sentence here.",
             "words": [
               {"word": " This", "start": 0.0, "end": 0.4},
               {"word": " is", "start": 0.4, "end": 0.6},
               {"word": " a", "start": 0.6, "end": 0.7},
               {"word": " test.", "start": 0.7, "end": 1.2},
               {"word": " Another", "start": 3.0, "end": 3.4},
               {"word": " sentence", "start": 3.4, "end": 3.9},
               {"word": " here.", "start": 3.9, "end": 4.2}
             ]}
        ]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(
            cues,
            vec![
                cue(0, 1200, "This is a test.", None),
                cue(3000, 4200, "Another sentence here.", None),
            ]
        );
    }

    #[test]
    fn proportional_split_without_word_timing() {
        let json = r#"[{"start": 1.0, "end": 3.0, "text": "你好世界。再见。"}]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(
            cues,
            vec![
                cue(1000, 2250, "你好世界。", None),
                cue(2250, 3000, "再见。", None),
            ]
        );
    }

    #[test]
    fn korean_keeps_spaces_with_and_without_word_timing() {
        let timed = r#"[{"start": 0.0, "end": 2.0, "text": "우리 가족은 왔습니다.", "words": [
            {"word": "우리", "start": 0.0, "end": 0.5},
            {"word": "가족은", "start": 0.5, "end": 1.0},
            {"word": "왔습니다.", "start": 1.0, "end": 2.0}]}]"#;
        let plain = r#"[{"start": 0.0, "end": 2.0, "text": "우리 가족은 왔습니다."}]"#;
        for json in [timed, plain] {
            assert_eq!(parse_asr(json).unwrap()[0].text, "우리 가족은 왔습니다.");
        }
    }

    #[test]
    fn long_cjk_text_splits_on_width_limit() {
        let text = "字".repeat(60);
        let json = format!(r#"[{{"start": 0.0, "end": 6.0, "text": "{text}"}}]"#);
        let cues = parse_asr(&json).unwrap();
        assert_valid(&cues);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text.chars().count(), 42);
        assert_eq!((cues[1].start_ms, cues[1].end_ms), (4200, 6000));
        assert_eq!(cues[1].text.chars().count(), 18);
    }

    #[test]
    fn long_english_without_punctuation_splits_proportionally() {
        let words: Vec<&str> = [
            "one",
            "two",
            "three",
            "four",
            "five",
            "six",
            "seven",
            "eight",
            "nine",
            "ten",
            "eleven",
            "twelve",
            "thirteen",
            "fourteen",
            "fifteen",
            "sixteen",
            "seventeen",
            "eighteen",
            "nineteen",
            "twenty",
        ]
        .into_iter()
        .cycle()
        .take(40)
        .collect();
        let text = words.join(" ");
        let json = format!(r#"[{{"start": 0.0, "end": 10.0, "text": "{text}"}}]"#);
        let cues = parse_asr(&json).unwrap();
        assert_valid(&cues);
        assert!(cues.len() >= 3, "expected several cues, got {}", cues.len());
        assert!(cues.iter().all(|c| text_width(&c.text) <= MAX_CUE_WIDTH));
        assert_eq!(cues.first().unwrap().start_ms, 0);
        assert_eq!(cues.last().unwrap().end_ms, 10_000);
        let joined = cues
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, text);
    }

    #[test]
    fn timed_words_respect_duration_and_width_limits() {
        let words: Vec<String> = (0..40).map(|i| format!("word{i:02}")).collect();
        let text = words.join(" ");
        let words_json: Vec<String> = words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                format!(
                    r#"{{"text": "{w}", "offsets": {{"from": {}, "to": {}}}}}"#,
                    i * 1000,
                    i * 1000 + 500
                )
            })
            .collect();
        let json = format!(
            r#"{{"offsets": {{"from": 0, "to": 40000}}, "text": "{text}", "words": [{}]}}"#,
            words_json.join(", ")
        );
        let cues = parse_asr(&json).unwrap();
        assert_valid(&cues);
        assert_eq!(cues.len(), 6);
        assert!(cues.iter().all(|c| text_width(&c.text) <= MAX_CUE_WIDTH));
        assert!(cues.iter().all(|c| c.end_ms - c.start_ms <= MAX_CUE_MS));
        let joined = cues
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, text);
    }

    #[test]
    fn special_tokens_are_stripped_from_text() {
        let json = r#"[{"offsets": {"from": 0, "to": 2000},
            "text": "<|en|> Hello world. <|notimestamps|>"}]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(cues, vec![cue(0, 2000, "Hello world.", None)]);
    }

    #[test]
    fn sentencepiece_tokens_rebuild_text_with_byte_fallback() {
        let json = r#"[{"offsets": {"from": 0, "to": 2000}, "tokens": [
            {"text": "▁博", "p": 1.0},
            {"text": "物", "p": 1.0},
            {"text": "<0xE9>", "p": 1.0},
            {"text": "<0xA6>", "p": 1.0},
            {"text": "<0x86>", "p": 1.0},
            {"text": "。", "p": 1.0}
        ]}]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(cues, vec![cue(0, 2000, "博物馆。", None)]);
    }

    #[test]
    fn timed_tokens_group_into_words() {
        let json = r#"[{"offsets": {"from": 0, "to": 3000}, "tokens": [
            {"text": "▁ex", "t0": 5, "t1": 8},
            {"text": "pl", "t0": 8, "t1": 10},
            {"text": "ore", "t0": 10, "t1": 15},
            {"text": "▁now", "t0": 20, "t1": 30}
        ]}]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(cues, vec![cue(50, 300, "explore now", None)]);
    }

    #[test]
    fn segment_bounds_repair_neighbors_and_estimates() {
        let json = r#"[
            {"offsets": {"from": 0, "to": 3000}, "text": "first segment here."},
            {"offsets": {"from": 2000, "to": 4000}, "text": "second segment here."},
            {"offsets": {"from": 3500, "to": 3500}, "text": "zero width."}
        ]"#;
        let cues = parse_asr(json).unwrap();
        assert_valid(&cues);
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0], cue(0, 3000, "first segment here.", None));
        assert_eq!(cues[1], cue(3000, 4000, "second segment here.", None));
        assert_eq!(cues[2].text, "zero width.");
        assert_eq!((cues[2].start_ms, cues[2].end_ms), (4000, 5115));
    }

    #[test]
    fn t0_t1_centiseconds_without_segment_bounds() {
        let json = r#"[{"text": "hi there", "words": [
            {"text": "hi", "t0": 10, "t1": 20},
            {"text": "there", "t0": 25, "t1": 40}
        ]}]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(cues, vec![cue(100, 400, "hi there", None)]);
    }

    #[test]
    fn mixed_timed_and_untimed_words_fill_gaps() {
        let json = r#"[{"start": 0.0, "end": 0.3, "text": "a b c", "words": [
            {"word": "a", "offsets": {"from": 0, "to": 100}},
            {"word": "b"},
            {"word": "c", "offsets": {"from": 200, "to": 300}}
        ]}]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(cues, vec![cue(0, 300, "a b c", None)]);
    }

    #[test]
    fn timestamp_strings_are_parsed_for_bounds() {
        let json = r#"[{"timestamps": {"from": "00:01:02,345", "to": "00:01:05,000"},
            "text": "string bounds."}]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(cues, vec![cue(62_345, 65_000, "string bounds.", None)]);
    }

    #[test]
    fn short_cues_stretch_into_the_following_gap() {
        let json = r#"[{"offsets": {"from": 0, "to": 1}, "text": "x"},
                       {"offsets": {"from": 5000, "to": 6000}, "text": "y."}]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(cues[0], cue(0, 120, "x", None));
        assert_eq!(cues[1], cue(5000, 6000, "y.", None));
    }

    #[test]
    fn unrecognized_json_is_an_error() {
        assert!(parse_asr("not json").is_err());
        assert!(parse_asr("{\"foo\": 1}").is_err());
        assert!(parse_asr("[42, true]").is_err());
        assert!(parse_asr("[]").unwrap().is_empty());
        assert!(parse_asr("{\"transcription\": []}").unwrap().is_empty());
    }

    #[test]
    fn empty_and_whitespace_segments_are_dropped() {
        let json = r#"[
            {"offsets": {"from": 0, "to": 1000}, "text": "   "},
            {"offsets": {"from": 1000, "to": 2000}, "text": "real words."}
        ]"#;
        let cues = parse_asr(json).unwrap();
        assert_eq!(cues, vec![cue(1000, 2000, "real words.", None)]);
    }

    #[test]
    fn render_srt_bilingual_and_modes() {
        let cues = vec![
            cue(0, 2000, "Hello", Some("你好")),
            cue(2500, 4123, "World", Some("世界")),
        ];
        assert_eq!(
            render(&cues, Mode::Bilingual, Format::Srt).unwrap(),
            "1\n00:00:00,000 --> 00:00:02,000\nHello\n你好\n\n2\n00:00:02,500 --> 00:00:04,123\nWorld\n世界\n"
        );
        assert_eq!(
            render(&cues, Mode::Original, Format::Srt).unwrap(),
            "1\n00:00:00,000 --> 00:00:02,000\nHello\n\n2\n00:00:02,500 --> 00:00:04,123\nWorld\n"
        );
        assert_eq!(
            render(&cues, Mode::Translated, Format::Srt).unwrap(),
            "1\n00:00:00,000 --> 00:00:02,000\n你好\n\n2\n00:00:02,500 --> 00:00:04,123\n世界\n"
        );
    }

    #[test]
    fn render_vtt_and_txt() {
        let cues = vec![
            cue(0, 2000, "Hello", Some("你好")),
            cue(2500, 4123, "World", Some("世界")),
        ];
        assert_eq!(
            render(&cues, Mode::Bilingual, Format::Vtt).unwrap(),
            "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nHello\n你好\n\n00:00:02.500 --> 00:00:04.123\nWorld\n世界\n"
        );
        assert_eq!(
            render(&cues, Mode::Bilingual, Format::Txt).unwrap(),
            "Hello\n你好\n\nWorld\n世界\n"
        );
        assert_eq!(
            render(&cues, Mode::Original, Format::Txt).unwrap(),
            "Hello\n\nWorld\n"
        );
    }

    #[test]
    fn missing_translation_is_strictly_rejected() {
        let cues = vec![
            cue(0, 1000, "Hello", None),
            cue(1500, 2500, "World", Some("")),
        ];
        let err = render(&cues, Mode::Bilingual, Format::Srt).unwrap_err();
        assert!(err.to_string().contains("第 1 条"), "{err}");
        assert!(render(&cues, Mode::Translated, Format::Vtt).is_err());
        assert!(render(&cues, Mode::Original, Format::Srt).is_ok());
        let blank = vec![cue(0, 1000, "Hello", Some("   "))];
        assert!(render(&blank, Mode::Translated, Format::Txt).is_err());
    }

    #[test]
    fn render_skips_empty_text_and_fixes_inverted_times() {
        let cues = vec![
            cue(2000, 1000, "A", Some("甲")),
            cue(3000, 4000, "   ", Some("空")),
        ];
        let srt = render(&cues, Mode::Bilingual, Format::Srt).unwrap();
        assert_eq!(srt, "1\n00:00:02,000 --> 00:00:02,001\nA\n甲\n");
    }

    #[test]
    fn render_empty_cue_list() {
        assert_eq!(render(&[], Mode::Original, Format::Srt).unwrap(), "");
        assert_eq!(render(&[], Mode::Original, Format::Txt).unwrap(), "");
        assert_eq!(
            render(&[], Mode::Translated, Format::Vtt).unwrap(),
            "WEBVTT\n\n"
        );
    }

    #[test]
    fn translations_are_normalized_to_single_lines() {
        let cues = vec![cue(0, 1000, "Hi", Some("你\n\n好 world"))];
        let srt = render(&cues, Mode::Translated, Format::Srt).unwrap();
        assert_eq!(srt, "1\n00:00:00,000 --> 00:00:01,000\n你 好 world\n");
    }

    #[test]
    fn timestamp_string_parsing() {
        assert_eq!(parse_ts_string("00:00:04,410"), Some(4410));
        assert_eq!(parse_ts_string("00:01:02.345"), Some(62_345));
        assert_eq!(parse_ts_string("01:00:00,000"), Some(3_600_000));
        assert_eq!(parse_ts_string("12.5"), Some(12_500));
        assert_eq!(parse_ts_string("nonsense"), None);
        assert_eq!(parse_ts_string(""), None);
    }
}
