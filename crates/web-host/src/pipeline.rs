//! One subtitle session: streams in, one recognition at a time out
//! (tech spec §6.2–6.4). Single-threaded; decoders and the recogniser report
//! back through `Event`.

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

use tr_core::Cue;

use crate::{
    Event,
    audio::{Decoder, Output, PER_MS, Store},
    chunk,
    protocol::{Line, Outgoing},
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

struct Job {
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

pub struct Session {
    pub id: String,
    source: String,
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
    status: Option<(&'static str, Vec<(i64, i64)>)>,
    status_at: Instant,
    /// Set after an unrecoverable engine failure.
    pub failed: bool,
}

impl Session {
    pub fn new(
        id: String,
        source: String,
        duration_ms: Option<f64>,
        ffmpeg: PathBuf,
        data_dir: PathBuf,
        recognize: Recognize,
        events: Sender<Event>,
    ) -> io::Result<Self> {
        let now = Instant::now();
        Ok(Self {
            id,
            source,
            duration: duration_ms.map(|ms| ms as i64 * PER_MS),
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
        self.seeked |= (ms - self.playhead_ms()).abs() > JUMP_MS;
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
        self.duration.is_some_and(|d| end >= d - SEC / 2)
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
                None if continues => chunk::NORMAL,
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
        let language = if self.source != "auto" {
            self.source.clone()
        } else {
            self.locked_language.unwrap_or("auto").to_owned()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (recognize, events, stop) =
            (self.recognize.clone(), self.events.clone(), cancel.clone());
        let thread = thread::spawn(move || {
            let result = recognize(&wav, &language, &stop);
            let _ = std::fs::remove_file(&wav);
            let _ = events.send(Event::Asr(id, result));
        });
        self.job = Some(Job {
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
        self.lock_language(&cues);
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
            let lines = cues
                .into_iter()
                .filter_map(|cue| {
                    let begin = from.saturating_add(cue.start_ms.min(1 << 40) as i64);
                    let stop = from.saturating_add(cue.end_ms.min(1 << 40) as i64);
                    (begin < to).then(|| Line {
                        start_ms: begin,
                        end_ms: stop.min(end / PER_MS).max(begin + 1),
                        text: cue.text,
                    })
                })
                .collect();
            out.push(Outgoing::Cues {
                session: self.id.clone(),
                from,
                to,
                cues: lines,
            });
        }
        self.store.remove(start, commit);
        self.store.processed.insert(start, commit);
        match held {
            Some(held) => self.carry = Some((held, end - held)),
            None if self.carry.is_some_and(|c| c.0 == start) => self.carry = None,
            None => {}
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
        let changed = self
            .status
            .as_ref()
            .is_none_or(|(p, r)| *p != phase || *r != processed);
        if changed && (self.status.is_none() || self.status_at.elapsed() >= Duration::from_secs(1))
        {
            self.status = Some((phase, processed.clone()));
            self.status_at = Instant::now();
            out.push(Outgoing::Status {
                session: self.id.clone(),
                phase,
                processed,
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
