//! One subtitle session: streams in, one recognition and one translation at a
//! time out (tech spec §6.2–6.5). Single-threaded; decoders, the recogniser and
//! the translator report back through `Event`.

use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::Sender,
    },
    thread,
    time::{Duration, Instant},
};

use tr_core::{AsrChoice, Cue};

use crate::{
    Event,
    audio::{Decoder, Output, PER_MS, Ranges, Store},
    chunk,
    protocol::{Line, Outgoing},
    translate::{self, Failure, Request, Work},
};

pub type Recognize =
    Arc<dyn Fn(&Path, &str, &AtomicBool) -> anyhow::Result<Vec<Cue>> + Send + Sync>;

const SEC: i64 = 16_000;
/// Compressed bytes waiting for ffmpeg.
const MAX_QUEUED: usize = 64 * 1024 * 1024;
const MAX_DECODERS: usize = 8;
/// Without new audio for this long, waiting for more is pointless. Players
/// that have buffered ahead append a segment every few seconds, so the long
/// wait applies unless the playhead is about to need the audio.
const STALE_NEAR: Duration = Duration::from_secs(3);
const STALE: Duration = Duration::from_secs(10);
/// A playback position this far from the expected one is a seek.
const JUMP_MS: f64 = 3000.0;
/// `behind`: this much ahead of the playhead not ready for this long.
const AHEAD: i64 = 3 * SEC;
const BEHIND_AFTER: Duration = Duration::from_secs(10);
/// A sentence ends at a pause this long even without punctuation, ...
const SENTENCE_GAP_MS: i64 = 2000;
/// ... or when it is this long.
const SENTENCE_CUES: usize = 8;
const SENTENCE_CHARS: usize = 200;
/// Older sentences say nothing about the current one.
const BACKGROUND_MS: i64 = 30_000;
/// A whole film of given cues is translated only this close to the playhead.
const TRANSLATE_WINDOW_MS: i64 = 5 * 60_000;
/// Given cues go back in pieces: every translated sentence sends its piece
/// again, and Chrome takes 1 MiB a message. The byte limit counts cue text
/// before escaping and translation, which can each about double it.
const PIECE_MS: i64 = 60_000;
const PIECE_BYTES: usize = 128 * 1024;

static IDS: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    IDS.fetch_add(1, Ordering::Relaxed)
}

struct Stream {
    number: u64,
    next_seq: u64,
    decoder: Option<u64>,
    dead: bool,
}

struct Running {
    decoder: Decoder,
    offset: i64,
    samples: usize,
}

/// A published cue, as the extension holds it.
struct Entry {
    line: Line,
    language: &'static str,
    /// The translation of the whole sentence this cue is part of.
    sentence: Option<String>,
    failed: bool,
}

struct Translating {
    id: u64,
    /// Start and text of each cue: the result is for exactly these.
    cues: Vec<(i64, String)>,
    target: &'static str,
}

type StatusKey = (
    &'static str,
    Vec<(i64, i64)>,
    Option<&'static str>,
    bool,
    Option<i64>,
);

struct Job {
    source: &'static str,
    id: u64,
    start: i64,
    end: i64,
    carried: bool,
    retried: bool,
    cancel: Arc<AtomicBool>,
    started: Instant,
    thread: Option<thread::JoinHandle<()>>,
}

struct Playback {
    ms: f64,
    rate: f64,
    paused: bool,
    at: Instant,
}

pub struct Options {
    pub id: String,
    pub source: &'static str,
    pub target: &'static str,
    /// False in mode `original`.
    pub translate: bool,
    pub asr: AsrChoice,
    pub duration_ms: Option<f64>,
    pub live: bool,
}

pub struct Session {
    pub id: String,
    pub source: &'static str,
    pub target: &'static str,
    pub translate: bool,
    pub asr: AsrChoice,
    /// Sorted by start.
    entries: Vec<Entry>,
    /// Ranges sent as `cues`, without overlaps (ms).
    published: Vec<(i64, i64)>,
    /// Audio whose cues are on screen or that will never have any.
    ready: Ranges,
    /// Audio the extension brought cues for (samples).
    given: Ranges,
    translator: Sender<Work>,
    translating: Option<Translating>,
    translator_gone: bool,
    behind: bool,
    behind_since: Option<Instant>,
    /// Follow-live: never "behind", and no chunk waits longer than a first one.
    live: bool,
    /// Video length in samples.
    duration: Option<i64>,
    ffmpeg: PathBuf,
    data_dir: PathBuf,
    recognize: Recognize,
    tmp: tempfile::TempDir,
    events: Sender<Event>,
    stream: Option<Stream>,
    /// Ordered by age.
    decoders: BTreeMap<u64, Running>,
    queued: Arc<AtomicUsize>,
    pub store: Store,
    playback: Playback,
    seeked: bool,
    job: Option<Job>,
    retry: Option<(i64, i64)>,
    /// Start and length of a sentence held back for more audio.
    carry: Option<(i64, i64)>,
    failures: u32,
    locked_language: Option<&'static str>,
    last_language: &'static str,
    last_audio: Instant,
    heard: bool,
    unsupported: bool,
    status: Option<StatusKey>,
    status_at: Instant,
    /// Set after an unrecoverable engine failure.
    pub failed: bool,
}

impl Session {
    pub fn new(
        options: Options,
        ffmpeg: PathBuf,
        data_dir: PathBuf,
        recognize: Recognize,
        translator: Sender<Work>,
        events: Sender<Event>,
    ) -> io::Result<Self> {
        let now = Instant::now();
        Ok(Self {
            id: options.id,
            source: options.source,
            target: options.target,
            translate: options.translate,
            asr: options.asr,
            entries: Vec::new(),
            published: Vec::new(),
            ready: Ranges::default(),
            given: Ranges::default(),
            translator,
            translating: None,
            translator_gone: false,
            behind: false,
            behind_since: None,
            live: options.live,
            duration: options.duration_ms.map(|ms| ms as i64 * PER_MS),
            ffmpeg,
            data_dir,
            recognize,
            tmp: tempfile::Builder::new().prefix("easytitle-").tempdir()?,
            events,
            stream: None,
            decoders: BTreeMap::new(),
            queued: Arc::default(),
            store: Store::default(),
            playback: Playback {
                ms: 0.0,
                rate: 1.0,
                paused: true,
                at: now,
            },
            seeked: false,
            job: None,
            retry: None,
            carry: None,
            failures: 0,
            locked_language: None,
            last_language: "auto",
            last_audio: now,
            heard: false,
            unsupported: false,
            status: None,
            status_at: now,
            failed: false,
        })
    }

    pub fn media(
        &mut self,
        number: u64,
        seq: u64,
        offset_ms: f64,
        data: Vec<u8>,
        out: &mut Vec<Outgoing>,
    ) {
        let current = self.stream.as_ref().map(|s| s.number);
        if current.is_some_and(|c| number < c) {
            return;
        }
        if current != Some(number) {
            // The old ffmpeg drains; its remaining audio is still good.
            if let Some(id) = self.stream.as_ref().and_then(|s| s.decoder)
                && let Some(old) = self.decoders.get_mut(&id)
            {
                old.decoder.close_input();
            }
            self.stream = Some(Stream {
                number,
                next_seq: 0,
                decoder: None,
                dead: false,
            });
        }
        let stream = self.stream.as_mut().unwrap();
        if stream.dead || seq < stream.next_seq {
            return;
        }
        if seq > stream.next_seq {
            stream.dead = true;
            if let Some(id) = stream.decoder.take() {
                self.decoders.remove(&id);
            }
            out.push(Outgoing::Resend {
                session: self.id.clone(),
                stream: number,
            });
            return;
        }
        stream.next_seq += 1;
        let id = match stream.decoder {
            Some(id) => id,
            None => {
                while self.decoders.len() >= MAX_DECODERS {
                    self.decoders.pop_first();
                }
                let id = next_id();
                match Decoder::spawn(
                    &self.ffmpeg,
                    &self.data_dir,
                    id,
                    &self.events,
                    self.queued.clone(),
                ) {
                    Ok(decoder) => {
                        stream.decoder = Some(id);
                        self.decoders.insert(
                            id,
                            Running {
                                decoder,
                                offset: (offset_ms * PER_MS as f64).round() as i64,
                                samples: 0,
                            },
                        );
                        id
                    }
                    Err(err) => {
                        eprintln!("cannot start ffmpeg: {:?}", err.kind());
                        self.fail("cannot start the decoder", out);
                        return;
                    }
                }
            }
        };
        let Some(running) = self.decoders.get(&id) else {
            return;
        };
        if self.queued.load(Ordering::Relaxed) + data.len() > MAX_QUEUED {
            eprintln!("decoder queue full, dropping stream {number}");
            stream.dead = true;
            self.decoders.remove(&id);
            return;
        }
        self.queued.fetch_add(data.len(), Ordering::Relaxed);
        running.decoder.write(data);
    }

    pub fn audio(&mut self, id: u64, output: Output, out: &mut Vec<Outgoing>) {
        let playhead = self.playhead();
        let Some(running) = self.decoders.get_mut(&id) else {
            return;
        };
        let closed = matches!(output, Output::Closed);
        for (pts, samples) in running.decoder.matcher.push(output) {
            let start = pts.saturating_add(running.offset);
            if start.unsigned_abs() > 100 * 3600 * SEC as u64 {
                continue;
            }
            running.samples += samples.len();
            self.store.add(start, &samples, playhead);
            self.heard = true;
            self.last_audio = Instant::now();
        }
        if !closed {
            return;
        }
        running.decoder.open_outputs -= 1;
        if running.decoder.open_outputs > 0 {
            return;
        }
        let ok = running.decoder.wait().is_some_and(|s| s.success());
        let silent = running.samples == 0;
        self.decoders.remove(&id);
        if let Some(stream) = self.stream.as_mut()
            && stream.decoder == Some(id)
        {
            // It exited although its input was still open.
            stream.dead = true;
            stream.decoder = None;
        }
        if !ok {
            eprintln!("ffmpeg could not decode a stream");
        }
        if (!ok || silent) && !self.heard && !self.unsupported && self.decoders.is_empty() {
            self.unsupported = true;
            out.push(Outgoing::session_error(
                &self.id,
                "UNSUPPORTED_MEDIA",
                "cannot decode this audio",
            ));
        }
    }

    fn playhead_ms(&self) -> f64 {
        let p = &self.playback;
        let elapsed = if p.paused {
            0.0
        } else {
            p.at.elapsed().as_secs_f64() * 1000.0 * p.rate
        };
        p.ms + elapsed
    }

    fn playhead(&self) -> i64 {
        (self.playhead_ms() * PER_MS as f64) as i64
    }

    pub fn playback(&mut self, ms: f64, rate: f64, paused: bool) {
        if (ms - self.playhead_ms()).abs() > JUMP_MS {
            self.seeked = true;
            (self.behind, self.behind_since) = (false, None);
        }
        self.playback = Playback {
            ms,
            rate,
            paused,
            at: Instant::now(),
        };
    }

    /// Call after every event and a few times a second.
    pub fn tick(&mut self, out: &mut Vec<Outgoing>) {
        if self.seeked {
            self.cancel_if_unrelated();
        }
        if self.job.is_none() && !self.failed {
            self.schedule(out);
        }
        self.translate_next();
        self.check_behind();
        self.report(out);
    }

    fn cancel_if_unrelated(&mut self) {
        let at = self.playhead();
        let Some(job) = &self.job else {
            self.seeked = false;
            return;
        };
        if at >= job.start - 5 * SEC && at <= job.end + 5 * SEC {
            self.seeked = false;
        } else if self
            .store
            .chunks
            .iter()
            .any(|(&s, c)| s < at + 10 * SEC && s + c.len() as i64 > at)
        {
            job.cancel.store(true, Ordering::Relaxed);
            // Its retry would go back to the old position.
            self.retry = None;
            self.seeked = false;
        }
    }

    fn next_to(ranges: &[(i64, i64)], at: i64, side: fn(&(i64, i64)) -> i64) -> bool {
        ranges.iter().any(|r| (side(r) - at).abs() <= 20 * PER_MS)
    }

    /// Processed or given-up audio begins where this run ends.
    fn closed(&self, end: i64) -> bool {
        Self::next_to(&self.store.processed.0, end, |r| r.0)
            || Self::next_to(&self.store.skipped.0, end, |r| r.0)
    }

    fn ended(&self, end: i64) -> bool {
        // A recorded video may still be loading: the length it had when the
        // session began would cut every later second off on its own.
        !self.live && self.duration.is_some_and(|d| end >= d - SEC / 2)
    }

    /// Nearest to the playhead first: forward, then backfill. Returns the
    /// next chunk and whether it continues a held sentence.
    fn next_chunk(&mut self) -> Option<(i64, i64, bool)> {
        let at = self.playhead();
        let quiet = self.last_audio.elapsed();
        let runs: Vec<(i64, i64)> = self
            .store
            .chunks
            .iter()
            .map(|(&s, c)| (s, s + c.len() as i64))
            .collect();
        let forward = runs.iter().filter(|r| r.1 > at);
        let backward = runs.iter().rev().filter(|r| r.1 <= at);
        for &(first, end) in forward.chain(backward) {
            let held = self.carry.filter(|c| c.0 == first).map(|c| c.1);
            // Far inside a run (seek, or falling behind): start at the
            // playhead and backfill the rest later.
            let start = if held.is_none() && at < end && at - first > 10 * SEC {
                at - 2 * SEC
            } else {
                first
            };
            let len = end - start;
            let continues = Self::next_to(&self.store.processed.0, start, |r| r.1);
            let limits = match held {
                Some(held) => chunk::carried(held as usize),
                None if continues && !self.live => chunk::NORMAL,
                None => chunk::FIRST,
            };
            let close = at >= start - 5 * SEC && at <= end + 5 * SEC;
            let near = close && len >= held.map_or(limits.min as i64, |h| h + 3 * SEC);
            let stale = quiet >= STALE || (close && quiet >= STALE_NEAR);
            let last = self.closed(end) || self.ended(end) || stale;
            let Some(samples) = self.store.slice(start, end) else {
                continue;
            };
            let Some(take) = chunk::cut(samples, limits, last || near) else {
                continue;
            };
            let stop = start + take as i64;
            if take < SEC as usize / 5 {
                // Too short to hold a word.
                self.store.remove(start, stop);
                self.store.processed.insert(start, stop);
                self.ready.insert(start, stop);
                continue;
            }
            return Some((start, stop, held.is_some()));
        }
        None
    }

    fn schedule(&mut self, out: &mut Vec<Outgoing>) {
        let (start, end, carried, retried) = match self.retry.take() {
            Some((start, end)) => (start, end, self.carry.is_some_and(|c| c.0 == start), true),
            None => match self.next_chunk() {
                Some((start, end, carried)) => (start, end, carried, false),
                None => return,
            },
        };
        let Some(samples) = self.store.slice(start, end) else {
            return;
        };
        let id = next_id();
        let wav = self.tmp.path().join(format!("{id}.wav"));
        if let Err(err) = write_wav(&wav, samples) {
            eprintln!("cannot write audio: {:?}", err.kind());
            self.fail("cannot write temporary audio", out);
            return;
        }
        let source = self.source;
        let language = if source != "auto" {
            source
        } else {
            self.locked_language.unwrap_or("auto")
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (recognize, events, stop) =
            (self.recognize.clone(), self.events.clone(), cancel.clone());
        let thread = thread::spawn(move || {
            let result = recognize(&wav, language, &stop);
            let _ = std::fs::remove_file(&wav);
            let _ = events.send(Event::Asr(id, result));
        });
        self.job = Some(Job {
            source,
            id,
            start,
            end,
            carried,
            retried,
            cancel,
            started: Instant::now(),
            thread: Some(thread),
        });
    }

    pub fn recognised(
        &mut self,
        id: u64,
        result: anyhow::Result<Vec<Cue>>,
        out: &mut Vec<Outgoing>,
    ) {
        if self.job.as_ref().is_none_or(|j| j.id != id) {
            return;
        }
        let mut job = self.job.take().unwrap();
        if let Some(thread) = job.thread.take() {
            let _ = thread.join();
        }
        // Cues were given for all of it while it ran.
        if self
            .given
            .0
            .iter()
            .any(|r| r.0 <= job.start && job.end <= r.1)
        {
            return;
        }
        eprintln!(
            "recognition of {:.1} s at {:.1} s took {:.1} s",
            (job.end - job.start) as f64 / SEC as f64,
            job.start as f64 / SEC as f64,
            job.started.elapsed().as_secs_f64()
        );
        match result {
            Ok(cues) => {
                self.failures = 0;
                self.finish(&job, cues, out);
            }
            // Cancelled audio stays unprocessed.
            Err(_) if job.cancel.load(Ordering::Relaxed) => {}
            Err(err) => {
                // Only the first line: the rest can quote engine output.
                let text = format!("{err:#}");
                eprintln!(
                    "recognition failed: {}",
                    text.lines().next().unwrap_or_default()
                );
                if !job.retried {
                    self.retry = Some((job.start, job.end));
                    return;
                }
                self.store.remove(job.start, job.end);
                self.store.skipped.insert(job.start, job.end);
                self.ready.insert(job.start, job.end);
                self.failures += 1;
                if self.failures >= 3 {
                    self.fail("recognition keeps failing", out);
                }
            }
        }
    }

    fn fail(&mut self, detail: &'static str, out: &mut Vec<Outgoing>) {
        self.failed = true;
        out.push(Outgoing::session_error(&self.id, "ENGINE_FAILED", detail));
    }

    fn lock_language(&mut self, cues: &[Cue]) {
        if self.source != "auto" || self.locked_language.is_some() || cues.is_empty() {
            return;
        }
        let language = tr_core::detect_lang(cues);
        if language != "auto" && language == self.last_language {
            self.locked_language = Some(language);
        }
        self.last_language = language;
    }

    fn finish(&mut self, job: &Job, mut cues: Vec<Cue>, out: &mut Vec<Outgoing>) {
        // A job from before `configure` says nothing about the new source.
        if job.source == self.source {
            self.lock_language(&cues);
        }
        let language = match job.source {
            "auto" => self
                .locked_language
                .filter(|_| self.source == "auto")
                .unwrap_or_else(|| tr_core::detect_lang(&cues)),
            source => source,
        };
        let (start, end) = (job.start, job.end);
        let at = self.playhead();
        let more_expected = self.store.slice(start, end + SEC / 5).is_some()
            || !(self.closed(end) || self.ended(end) || self.last_audio.elapsed() >= STALE);
        if let Some(samples) = self.store.slice(start, end) {
            const MS: u64 = PER_MS as u64;
            for i in 0..cues.len() {
                let next = cues.get(i + 1).map_or(u64::MAX, |c| c.start_ms);
                let cue = &mut cues[i];
                let from = cue.start_ms.min(1 << 40) * MS;
                let to = next.min(1 << 40) * MS;
                let at = chunk::onset(samples, from as usize, to as usize) as u64;
                if at > from {
                    let length = cue.end_ms.saturating_sub(cue.start_ms).max(1);
                    cue.start_ms = at / MS;
                    // The reported end can be before the sound, or barely in it.
                    if cue.end_ms < cue.start_ms + 200 {
                        cue.end_ms = (cue.start_ms + length).min(next);
                    }
                }
            }
        }
        // Where an unfinished last sentence should be picked up again.
        let held = chunk::unfinished(&cues)
            .filter(|&i| more_expected && !(i == 0 && job.carried))
            .map(|i| {
                if i == 0 {
                    return start;
                }
                let onset = cues[i].start_ms.saturating_sub(200).max(cues[i - 1].end_ms);
                (start + onset as i64 * PER_MS).clamp(start, end)
            })
            .filter(|&from| end - from < chunk::MERGED_MAX as i64 - SEC);
        // The chunk may end inside a word the recogniser then left out.
        let spoken = cues.last().map_or(0, |c| c.end_ms.min(1 << 40) as i64);
        let cut_word = self
            .store
            .slice(start, end)
            .filter(|_| held.is_none() && more_expected)
            .and_then(chunk::cut_word)
            .map(|at| start + at as i64)
            .filter(|&at| at >= start + (spoken - 100) * PER_MS);
        let commit = held.or(cut_word).unwrap_or(end);
        // About to be needed: show it now, the next result replaces it.
        let urgent = held.is_some_and(|from| at >= from - 5 * SEC && at <= end + 5 * SEC);
        let publish = if urgent { end } else { commit };

        let (from, to) = (start / PER_MS, publish / PER_MS);
        if to > from {
            let lines: Vec<Line> = cues
                .into_iter()
                .filter_map(|cue| {
                    let begin = from.saturating_add(cue.start_ms.min(1 << 40) as i64);
                    let stop = from.saturating_add(cue.end_ms.min(1 << 40) as i64);
                    (begin < to).then(|| Line {
                        start_ms: begin,
                        end_ms: stop.min(end / PER_MS).max(begin + 1),
                        text: cue.text,
                        translation: None,
                    })
                })
                .collect();
            // What was given while this ran stays as given.
            let mut parts = vec![(from, to)];
            for &(a, b) in &self.given.0 {
                let (a, b) = (a / PER_MS, b / PER_MS);
                parts = parts
                    .iter()
                    .flat_map(|&(x, y)| [(x, y.min(a)), (x.max(b), y)])
                    .filter(|p| p.0 < p.1)
                    .collect();
            }
            for (a, b) in parts {
                let own = lines.iter().filter(|l| (a..b).contains(&l.start_ms));
                self.publish(a, b, own.cloned().collect(), language, out);
            }
        }
        self.ready.insert(start, commit.max(publish));
        self.store.remove(start, commit);
        self.store.processed.insert(start, commit);
        match held {
            Some(held) => self.carry = Some((held, end - held)),
            None if self.carry.is_some_and(|c| c.0 == start) => self.carry = None,
            None => {}
        }
    }

    /// Cues for `from..to` ms that need no recognition. Lines without a
    /// translation are translated like any other.
    pub fn provided(
        &mut self,
        from: i64,
        to: i64,
        mut lines: Vec<Line>,
        language: Option<&'static str>,
        out: &mut Vec<Outgoing>,
    ) {
        let (start, end) = (from * PER_MS, to * PER_MS);
        // A job reaching outside the range is still wanted.
        if let Some(job) = &self.job
            && start <= job.start
            && job.end <= end
        {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.carry = self.carry.filter(|c| !(start..end).contains(&c.0));
        self.given.insert(start, end);
        self.ready.insert(start, end);
        self.store.processed.insert(start, end);
        self.store.remove(start, end);
        self.heard = true;

        let language = language.unwrap_or_else(|| {
            let cues: Vec<Cue> = lines
                .iter()
                .map(|l| Cue {
                    start_ms: 0,
                    end_ms: 0,
                    text: l.text.clone(),
                    translation: None,
                })
                .collect();
            tr_core::detect_lang(&cues)
        });
        if self.source == "auto" && language != "auto" {
            self.locked_language = Some(language);
        }

        lines.sort_by_key(|l| l.start_ms);
        let size = |l: &Line| 64 + l.text.len() + l.translation.as_ref().map_or(0, String::len);
        let mut lines = lines.into_iter().peekable();
        let mut at = from;
        while at < to {
            let mut stop = to.min(at + PIECE_MS);
            let (mut piece, mut bytes) = (Vec::new(), 0);
            while let Some(first) = lines.next_if(|l| l.start_ms < stop) {
                // Cues that start together cannot be in different pieces.
                let begin = first.start_ms;
                let mut group = vec![first];
                group.extend(std::iter::from_fn(|| {
                    lines.next_if(|l| l.start_ms == begin)
                }));
                if bytes > 0 && bytes + group.iter().map(size).sum::<usize>() > PIECE_BYTES {
                    // This group opens the next piece.
                    stop = begin;
                    let rest: Vec<Line> = group.into_iter().chain(lines).collect();
                    lines = rest.into_iter().peekable();
                    break;
                }
                // ponytail: of more cues at one millisecond than fit a
                // message, the rest are dropped; no real track does that.
                for line in group {
                    if bytes + size(&line) <= PIECE_BYTES {
                        bytes += size(&line);
                        piece.push(line);
                    }
                }
            }
            self.publish(at, stop, piece, language, out);
            at = stop;
        }
    }

    pub fn set_asr(&mut self, asr: AsrChoice, recognize: Recognize) {
        (self.asr, self.recognize) = (asr, recognize);
    }

    pub fn set_source(&mut self, source: &'static str) {
        if source != self.source {
            self.source = source;
            self.locked_language = None;
            self.last_language = "auto";
        }
    }

    pub fn set_translation(
        &mut self,
        target: &'static str,
        translate: bool,
        out: &mut Vec<Outgoing>,
    ) {
        self.translate = translate;
        if target == self.target {
            return;
        }
        self.target = target;
        let mut stale = Vec::new();
        for entry in &mut self.entries {
            if entry.line.translation.take().is_some() {
                stale.push(entry.line.start_ms);
            }
            (entry.sentence, entry.failed) = (None, false);
        }
        // Takes the old language off the screen.
        self.resend(&stale, out);
    }

    fn message(&self, from: i64, to: i64) -> Outgoing {
        Outgoing::Cues {
            session: self.id.clone(),
            from,
            to,
            cues: self
                .entries
                .iter()
                .filter(|e| (from..to).contains(&e.line.start_ms))
                .map(|e| e.line.clone())
                .collect(),
        }
    }

    /// Sends again every published range that holds one of these cues.
    fn resend(&self, starts: &[i64], out: &mut Vec<Outgoing>) {
        for &(from, to) in &self.published {
            if starts.iter().any(|s| (from..to).contains(s)) {
                out.push(self.message(from, to));
            }
        }
    }

    fn publish(
        &mut self,
        from: i64,
        to: i64,
        lines: Vec<Line>,
        language: &'static str,
        out: &mut Vec<Outgoing>,
    ) {
        let range = |e: &Entry| (from..to).contains(&e.line.start_ms);
        let first = self.entries.partition_point(|e| e.line.start_ms < from);
        let count = self.entries[first..]
            .iter()
            .take_while(|e| range(e))
            .count();
        let old: Vec<Entry> = self.entries.drain(first..first + count).collect();
        let new: Vec<Entry> = lines
            .into_iter()
            .map(|mut line| {
                // Unchanged cues keep their translation, so it does not blink.
                let same = old.iter().find(|o| {
                    o.line.text == line.text && (o.line.start_ms - line.start_ms).abs() <= 200
                });
                line.translation = line
                    .translation
                    .or_else(|| same.and_then(|o| o.line.translation.clone()));
                Entry {
                    line,
                    language,
                    sentence: same.and_then(|o| o.sentence.clone()),
                    failed: same.is_some_and(|o| o.failed),
                }
            })
            .collect();
        self.entries.splice(first..first, new);
        self.published = self
            .published
            .iter()
            .flat_map(|&(a, b)| [(a, b.min(from)), (a.max(to), b)])
            .filter(|&(a, b)| a < b)
            .chain([(from, to)])
            .collect();
        self.published.sort_unstable();
        out.push(self.message(from, to));
    }

    /// Indexes of `entries`, one range per sentence.
    fn sentences(&self) -> Vec<std::ops::Range<usize>> {
        let mut all = Vec::new();
        let (mut first, mut chars) = (0, 0);
        for (i, entry) in self.entries.iter().enumerate() {
            chars += entry.line.text.chars().count();
            let ends = self.entries.get(i + 1).is_none_or(|next| {
                chunk::ends_sentence(&entry.line.text)
                    || next.line.start_ms - entry.line.end_ms > SENTENCE_GAP_MS
                    || next.language != entry.language
                    || i + 1 - first >= SENTENCE_CUES
                    || chars >= SENTENCE_CHARS
            });
            if ends {
                all.push(first..i + 1);
                (first, chars) = (i + 1, 0);
            }
        }
        all
    }

    /// One sentence at a time, so that the choice follows the playhead.
    fn translate_next(&mut self) {
        if !self.translate || self.translator_gone || self.translating.is_some() {
            return;
        }
        let sentences = self.sentences();
        let at = self.playhead() / PER_MS;
        let wanted = |s: &std::ops::Range<usize>| {
            let entries = &self.entries[s.clone()];
            entries[0].language != self.target
                && entries[entries.len() - 1].line.end_ms >= at - TRANSLATE_WINDOW_MS
                && entries[0].line.start_ms <= at + TRANSLATE_WINDOW_MS
                && entries
                    .iter()
                    .any(|e| e.line.translation.is_none() && !e.failed)
        };
        let ahead = |s: &std::ops::Range<usize>| self.entries[s.end - 1].line.end_ms >= at;
        let Some(index) = (0..sentences.len())
            .find(|&i| ahead(&sentences[i]) && wanted(&sentences[i]))
            .or_else(|| (0..sentences.len()).rfind(|&i| wanted(&sentences[i])))
        else {
            return;
        };
        let text_of = |s: &std::ops::Range<usize>| {
            translate::join(self.entries[s.clone()].iter().map(|e| e.line.text.as_str()))
        };
        let start = self.entries[sentences[index].start].line.start_ms;
        let before: Vec<_> = sentences[index.saturating_sub(2)..index]
            .iter()
            .filter(|s| start - self.entries[s.end - 1].line.end_ms <= BACKGROUND_MS)
            .collect();
        let cues = &self.entries[sentences[index].clone()];
        let id = next_id();
        let request = Request {
            id,
            text: text_of(&sentences[index]),
            previous: before
                .last()
                .and_then(|s| self.entries[s.start].sentence.clone()),
            background: before.iter().map(|s| text_of(s)).collect(),
            target: self.target,
        };
        self.translating = Some(Translating {
            id,
            cues: cues
                .iter()
                .map(|e| (e.line.start_ms, e.line.text.clone()))
                .collect(),
            target: self.target,
        });
        let _ = self.translator.send(Work::Translate(request));
    }

    pub fn translated(
        &mut self,
        id: u64,
        result: Result<String, Failure>,
        out: &mut Vec<Outgoing>,
    ) {
        let Some(job) = self.translating.take_if(|t| t.id == id) else {
            return;
        };
        if result == Err(Failure::Start) {
            self.translator_gone = true;
            out.push(Outgoing::Error {
                code: "TRANSLATE_FAILED",
                session: Some(self.id.clone()),
                retryable: true,
                detail: "cannot start the translator",
                protocol: None,
                host_version: None,
            });
            return;
        }
        // Another target, or cues that have been replaced since: drop it.
        let found: Option<Vec<usize>> = job
            .cues
            .iter()
            .map(|(start, text)| {
                self.entries
                    .iter()
                    .position(|e| e.line.start_ms == *start && e.line.text == *text)
            })
            .collect();
        let Some(found) = found.filter(|_| job.target == self.target && self.translate) else {
            return;
        };
        match result {
            Ok(translation) => {
                let durations: Vec<i64> = found
                    .iter()
                    .map(|&i| self.entries[i].line.end_ms - self.entries[i].line.start_ms)
                    .collect();
                let parts = translate::split(&translation, &durations);
                for (&i, part) in found.iter().zip(parts) {
                    self.entries[i].line.translation = Some(part);
                    self.entries[i].sentence = Some(translation.clone());
                }
                let starts: Vec<i64> = job.cues.iter().map(|c| c.0).collect();
                self.resend(&starts, out);
            }
            Err(_) => {
                for i in found {
                    self.entries[i].failed = true;
                }
            }
        }
    }

    /// The ready range holding the playhead.
    fn ready_at(&self, at: i64) -> Option<(i64, i64)> {
        // Audio rarely starts at exactly 0.
        self.ready
            .0
            .iter()
            .copied()
            .find(|r| r.0 <= at + SEC / 5 && at < r.1)
    }

    fn check_behind(&mut self) {
        let at = self.playhead();
        let mut until = at + AHEAD;
        if let Some(duration) = self.duration {
            until = until.min(duration - SEC / 2);
        }
        if self.live || until <= at || self.ready_at(at).is_some_and(|r| r.1 >= until) {
            (self.behind, self.behind_since) = (false, None);
        } else if self.playback.paused {
            self.behind_since = None;
        } else if self.behind_since.get_or_insert_with(Instant::now).elapsed() >= BEHIND_AFTER {
            self.behind = true;
        }
    }

    fn report(&mut self, out: &mut Vec<Outgoing>) {
        let phase = if !self.heard {
            "waiting"
        } else if self.job.is_some() || self.retry.is_some() || !self.store.chunks.is_empty() {
            "listening"
        } else {
            "idle"
        };
        let processed: Vec<(i64, i64)> = self
            .store
            .processed
            .0
            .iter()
            .map(|&(a, b)| (a / PER_MS, b / PER_MS))
            .collect();
        let language = match self.source {
            "auto" => self.locked_language,
            source => Some(source),
        };
        let prepared = self.ready_at(self.playhead()).map(|r| r.1 / PER_MS);
        let key = (phase, processed, language, self.behind, prepared);
        if self.status.as_ref() != Some(&key)
            && (self.status.is_none() || self.status_at.elapsed() >= Duration::from_secs(1))
        {
            self.status = Some(key.clone());
            self.status_at = Instant::now();
            let (phase, processed, language, behind, prepared_ms) = key;
            out.push(Outgoing::Status {
                session: self.id.clone(),
                phase,
                processed,
                language,
                behind,
                prepared_ms,
            });
        }
    }
}

impl Drop for Session {
    /// Decoders kill themselves; the recogniser kills its child when
    /// cancelled, and is joined so that it is reaped before we go on.
    fn drop(&mut self) {
        if let Some(mut job) = self.job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            if let Some(thread) = job.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

fn write_wav(path: &Path, samples: &[i16]) -> io::Result<()> {
    let data = samples.len() as u32 * 2;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend(b"RIFF");
    bytes.extend((36 + data).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(1u16.to_le_bytes()); // PCM
    bytes.extend(1u16.to_le_bytes()); // mono
    bytes.extend(16_000u32.to_le_bytes());
    bytes.extend(32_000u32.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(data.to_le_bytes());
    bytes.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    std::fs::File::create(path)?.write_all(&bytes)
}

#[cfg(test)]
mod tests;
