//! The translation thread (one `llama-server`, ever) and the text handling
//! around it: joining the cues of a sentence and splitting the translation back
//! (tech spec §6.5).

use std::{
    cell::Cell,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

use core_foundation_sys::{
    base::{CFIndex, CFRange, CFRelease, CFTypeRef},
    string::CFStringCreateWithCharacters,
    string_tokenizer::{
        CFStringTokenizerAdvanceToNextToken, CFStringTokenizerCreate,
        CFStringTokenizerGetCurrentTokenRange, kCFStringTokenizerTokenNone,
        kCFStringTokenizerUnitWordBoundary,
    },
};
use tr_core::translate::TranslatorSession;

use crate::{Event, children};

pub struct Request {
    pub id: u64,
    pub text: String,
    pub background: Vec<String>,
    pub previous: Option<String>,
    pub target: &'static str,
}

pub enum Work {
    Translate(Request),
    StopServer,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// There is no translation engine.
    Start,
    /// This sentence, after the retry inside tr-core.
    Sentence,
}

/// Dropping it kills the server and waits for the thread.
pub struct Translator {
    work: Option<Sender<Work>>,
    /// Only for shutdown: tr-core kills the server when it is set.
    cancel: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Translator {
    pub fn spawn(data_dir: PathBuf, events: Sender<Event>) -> Self {
        let (work, queue) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let thread = thread::spawn(move || run(queue, &events, data_dir, &stop));
        Self {
            work: Some(work),
            cancel,
            thread: Some(thread),
        }
    }

    pub fn sender(&self) -> Sender<Work> {
        self.work.clone().expect("only taken on drop")
    }

    pub fn stop_server(&self) {
        let _ = self.sender().send(Work::StopServer);
    }
}

impl Drop for Translator {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Sessions, and their senders, are gone by now or about to be.
        if let Some(work) = self.work.take() {
            let _ = work.send(Work::StopServer);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Server {
    data_dir: PathBuf,
    session: Option<TranslatorSession>,
    recorded: Option<u32>,
}

impl Server {
    fn translate(&mut self, request: &Request, cancel: &AtomicBool) -> Result<String, Failure> {
        let model = tr_core::cached_mt().ok_or(Failure::Start)?;
        self.load(&model, cancel, &|| {})?;
        let session = self.session.as_ref().ok_or(Failure::Start)?;
        let background: Vec<&str> = request.background.iter().map(String::as_str).collect();
        session
            .translate_with_context(
                &request.text,
                &background,
                request.previous.as_deref(),
                request.target,
                cancel,
            )
            .map_err(|err| {
                log("translation failed", &err);
                Failure::Sentence
            })
    }

    /// Makes sure a server for `model` is running. It is recorded as soon as it
    /// is spawned, so a host killed during the load leaves nothing behind.
    fn load(
        &mut self,
        model: &Path,
        cancel: &AtomicBool,
        on_recorded: &dyn Fn(),
    ) -> Result<(), Failure> {
        let started = std::time::Instant::now();
        let (dir, old) = (&self.data_dir, self.recorded);
        let spawned = Cell::new(None);
        let ready = tr_core::ensure_session_observed(
            &mut self.session,
            model,
            cancel,
            &|_, _| {},
            &|pid| {
                if let Some(old) = old {
                    let _ = children::forget(dir, old);
                }
                let exe = tr_core::resolve_bin("llama-server");
                if let Err(err) = children::record(dir, pid, &exe) {
                    eprintln!("cannot record child: {:?}", err.kind());
                }
                spawned.set(Some(pid));
                on_recorded();
            },
        )
        .map(drop);
        self.recorded = spawned.get().or(self.recorded);
        if let Err(err) = ready {
            log("cannot start the translator", &err);
            self.stop();
            return Err(Failure::Start);
        }
        if spawned.get().is_some() {
            eprintln!(
                "translator started in {:.1} s",
                started.elapsed().as_secs_f64()
            );
        }
        Ok(())
    }

    fn forget(&mut self) {
        if let Some(pid) = self.recorded.take() {
            let _ = children::forget(&self.data_dir, pid);
        }
    }

    fn stop(&mut self) {
        self.session = None;
        self.forget();
    }
}

/// Only the first line: the rest can quote text.
fn log(what: &str, err: &anyhow::Error) {
    let text = format!("{err:#}");
    eprintln!("{what}: {}", text.lines().next().unwrap_or_default());
}

fn run(queue: Receiver<Work>, events: &Sender<Event>, data_dir: PathBuf, cancel: &AtomicBool) {
    let mut server = Server {
        data_dir,
        session: None,
        recorded: None,
    };
    for work in queue {
        match work {
            _ if cancel.load(Ordering::Relaxed) => break,
            Work::StopServer => server.stop(),
            Work::Translate(request) => {
                let result = server.translate(&request, cancel);
                let _ = events.send(Event::Translated(request.id, result));
            }
        }
    }
    server.stop();
}

/// Chinese, Japanese and full-width characters, which need no spaces.
fn is_wide(c: char) -> bool {
    matches!(c,
        '\u{2E80}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FF65}'
        | '\u{20000}'..='\u{3FFFF}')
}

/// The cue texts of one sentence as one string.
pub fn join<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for part in parts.into_iter().map(str::trim) {
        if part.is_empty() {
            continue;
        }
        let tight =
            out.chars().next_back().is_none_or(is_wide) || part.chars().next().is_some_and(is_wide);
        if !tight {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// `text` cut at the system's word boundaries, punctuation and gaps included.
/// `None` if that fails or does not cover all of `text`.
fn word_tokens(text: &str) -> Option<Vec<String>> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let all = CFRange {
        location: 0,
        length: utf16.len() as CFIndex,
    };
    let mut ranges = Vec::new();
    // SAFETY: `utf16` holds `all.length` units and CF copies them. Both created
    // objects are checked for null, stay inside this block and are released
    // once, the tokenizer before the string it reads.
    unsafe {
        let string = CFStringCreateWithCharacters(std::ptr::null(), utf16.as_ptr(), all.length);
        if string.is_null() {
            return None;
        }
        let tokenizer = CFStringTokenizerCreate(
            std::ptr::null(),
            string,
            all,
            kCFStringTokenizerUnitWordBoundary,
            std::ptr::null(),
        );
        if !tokenizer.is_null() {
            while CFStringTokenizerAdvanceToNextToken(tokenizer) != kCFStringTokenizerTokenNone {
                ranges.push(CFStringTokenizerGetCurrentTokenRange(tokenizer));
            }
            CFRelease(tokenizer as CFTypeRef);
        }
        CFRelease(string as CFTypeRef);
    }
    // CF counts UTF-16 units; a range that splits a character fails to decode.
    let mut end = 0;
    let mut tokens = Vec::new();
    for range in ranges {
        let (from, length) = (range.location as usize, range.length as usize);
        if from != end || length == 0 {
            return None;
        }
        end += length;
        tokens.push(String::from_utf16(utf16.get(from..end)?).ok()?);
    }
    (end == utf16.len()).then_some(tokens)
}

/// Pieces that may start a new line: words, with their punctuation. Chinese and
/// Japanese words come from the system, else each character is its own piece.
fn units(text: &str) -> Vec<String> {
    const OPENING: &str = "（「『【《〈〔［｛([{“‘¿¡";
    const NEVER_FIRST: &str = "ぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮー々";
    let words = text.chars().any(is_wide).then(|| word_tokens(text));
    let pieces = words
        .flatten()
        .unwrap_or_else(|| text.chars().map(String::from).collect());
    let mut units: Vec<String> = Vec::new();
    // The next piece belongs to the current unit.
    let mut glue = false;
    for piece in pieces {
        let Some(c) = piece.chars().next() else {
            continue;
        };
        let opens = OPENING.contains(c);
        let closes =
            c.is_whitespace() || NEVER_FIRST.contains(c) || (!c.is_alphanumeric() && !opens);
        let word = units.last().and_then(|u| u.chars().next_back());
        let continues =
            !is_wide(c) && word.is_some_and(|p| !p.is_whitespace() && !is_wide(p)) && !opens;
        match units.last_mut() {
            Some(last) if glue || closes || continues => last.push_str(&piece),
            _ => units.push(piece),
        }
        glue = opens || (glue && c.is_whitespace());
    }
    units
}

/// Splits `translation` over cues lasting `durations`, in proportion to time
/// and preferably after punctuation. When there are fewer pieces than cues,
/// every cue gets the whole translation rather than nothing.
// ponytail: Chinese and Japanese word boundaries are the system tokenizer's;
// other unspaced scripts (Thai) still count as one piece.
pub fn split(translation: &str, durations: &[i64]) -> Vec<String> {
    let parts = durations.len();
    let units = units(translation.trim());
    if parts <= 1 || units.len() < parts {
        return vec![translation.trim().to_owned(); parts];
    }
    // Characters before each unit.
    let mut at = vec![0usize];
    for unit in &units {
        at.push(at[at.len() - 1] + unit.chars().count());
    }
    let total = at[units.len()] as f64;
    let time: f64 = durations.iter().map(|&d| d.max(1) as f64).sum();
    let bonus = total / (3 * parts) as f64;
    let after_punctuation = |i: usize| {
        units[i - 1]
            .trim_end()
            .ends_with(|c| "，。、；：？！,.;:?!…".contains(c))
    };
    let (mut out, mut from, mut elapsed) = (Vec::with_capacity(parts), 0, 0.0);
    for (k, &duration) in durations.iter().enumerate().take(parts - 1) {
        elapsed += duration.max(1) as f64;
        let goal = total * elapsed / time;
        let cost =
            |i: usize| (at[i] as f64 - goal).abs() - if after_punctuation(i) { bonus } else { 0.0 };
        // Leaves at least one unit for each later cue.
        let cut = (from + 1..=units.len() - (parts - 1 - k))
            .min_by(|&a, &b| cost(a).total_cmp(&cost(b)))
            .unwrap_or(from + 1);
        out.push(units[from..cut].concat().trim().to_owned());
        from = cut;
    }
    out.push(units[from..].concat().trim().to_owned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_chinese_and_japanese_words_whole() {
        for (text, words) in [
            (
                "当我们推进项目时，我们相遇了。",
                &["推进", "项目", "相遇"][..],
            ),
            ("今日は公園へ行きました。", &["今日", "公園"]),
            (
                "好😀的𠮷野家「推进项目」 OK 👨‍👩‍👧 e\u{301}。",
                &["推进", "项目", "OK", "👨‍👩‍👧"],
            ),
        ] {
            assert!(word_tokens(text).is_some(), "{text}");
            let units = units(text);
            assert_eq!(units.concat(), text);
            for word in words {
                assert!(units.iter().any(|u| u.contains(word)), "{word}: {units:?}");
            }
            for parts in 2..6 {
                let cues = split(text, &vec![1000; parts]);
                for word in words {
                    assert!(cues.iter().any(|c| c.contains(word)), "{word}: {cues:?}");
                }
            }
        }
    }

    #[test]
    fn records_the_server_before_it_loads_and_forgets_a_failed_one() {
        if !tr_core::resolve_bin("llama-server").is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("broken.gguf");
        std::fs::write(&model, "not a model").unwrap();
        let mut server = Server {
            data_dir: dir.path().to_path_buf(),
            session: None,
            recorded: None,
        };
        let recorded = || {
            std::fs::read_to_string(dir.path().join("web-host.pid"))
                .unwrap_or_default()
                .contains("llama-server")
        };
        let seen = Cell::new(false);
        let loaded = server.load(&model, &AtomicBool::new(false), &|| seen.set(recorded()));
        assert!(loaded.is_err());
        assert!(seen.get(), "not recorded while loading");
        assert!(!recorded(), "still recorded after the failed start");
    }

    #[test]
    fn joins_by_script() {
        assert_eq!(join(["We met", " at noon."]), "We met at noon.");
        assert_eq!(join(["今天天气", "很好。"]), "今天天气很好。");
        assert_eq!(join(["오늘은", "좋다."]), "오늘은 좋다.");
        assert_eq!(join(["これは", "GPU", "です"]), "これはGPUです");
    }

    #[test]
    fn splits_in_proportion_to_time_between_words() {
        assert_eq!(
            split("one two three four five six", &[1000, 2000]),
            ["one two", "three four five six"]
        );
        // Never inside a word, however uneven the times.
        assert_eq!(
            split("Internationalisation matters", &[5000, 100]),
            ["Internationalisation", "matters"]
        );
    }

    #[test]
    fn prefers_punctuation_and_keeps_it_with_the_text_before() {
        assert_eq!(
            split("今天天气很好，我们去公园吧。", &[1000, 1000]),
            ["今天天气很好，", "我们去公园吧。"]
        );
        let parts = split("他说「好」。然后走了。", &[1000, 1000, 1000]);
        assert_eq!(parts.concat(), "他说「好」。然后走了。");
        for part in &parts {
            assert!(
                !part.starts_with(['」', '。']) && !part.ends_with('「'),
                "{parts:?}"
            );
        }
    }

    #[test]
    fn falls_back_to_the_whole_translation() {
        assert_eq!(split("好。", &[1000, 1000]), ["好。", "好。"]);
        assert_eq!(split("Yes indeed", &[900]), ["Yes indeed"]);
        for part in split("สวัสดีครับ", &[1, 1, 1]) {
            assert_eq!(part, "สวัสดีครับ");
        }
    }
}
