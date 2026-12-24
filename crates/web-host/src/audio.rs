//! One ffmpeg per stream (tech spec §6.1) and the PCM it produces, kept on an
//! absolute 16 kHz video-time sample grid.

use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Sender},
    },
    thread,
};

use crate::{Event, children};

pub const PER_MS: i64 = 16;
/// Timestamp jitter below this is contiguous audio (20 ms).
const JITTER: i64 = 20 * PER_MS;
/// A decoder that starts mid-stream (after a seek) swallows its first codec
/// frame (64 ms for AAC). Such a hole in processed audio is not a real gap.
const FRAME_HOLE: i64 = 100 * PER_MS;
/// Unprocessed audio kept per session.
const MAX_STORED: usize = 30 * 60 * 16_000;

const FFMPEG_ARGS: &[&str] = &[
    "-hide_banner",
    "-nostats",
    "-loglevel",
    "info",
    "-copyts",
    "-probesize",
    "32768",
    "-analyzeduration",
    "0",
    "-fflags",
    "nobuffer",
    "-protocol_whitelist",
    "pipe",
    "-format_whitelist",
    "mov,matroska",
    "-i",
    "pipe:0",
    "-map",
    "0:a:0",
    "-vn",
    "-af",
    "aresample=16000,ashowinfo",
    "-ac",
    "1",
    "-f",
    "s16le",
    "-flush_packets",
    "1",
    "pipe:1",
];

pub enum Output {
    Pcm(Vec<u8>),
    /// One `ashowinfo` line: pts (in samples, `None` for NOPTS) and count.
    Info(Option<i64>, usize),
    /// stdout or stderr reached EOF.
    Closed,
}

/// `pts` is used rather than `pts_time`: the filter's time base is 1/16000, so
/// it is the same value without the decimal rounding.
fn parse_showinfo(line: &str) -> Option<(Option<i64>, usize)> {
    let fields = line.split_once("ashowinfo")?.1;
    let field = |name: &str| {
        let rest = fields.split_once(name)?.1.trim_start();
        rest.split_whitespace().next()
    };
    let count = field(" nb_samples:")?.parse().ok()?;
    let pts = field(" pts:")?.parse().ok();
    Some((pts, count))
}

/// Pairs ffmpeg's stdout bytes with its stderr lines, whichever comes first.
#[derive(Default)]
pub struct Matcher {
    info: VecDeque<(Option<i64>, usize)>,
    bytes: Vec<u8>,
    next: Option<i64>,
}

impl Matcher {
    /// Returns timed runs of samples that are now complete.
    pub fn push(&mut self, output: Output) -> Vec<(i64, Vec<i16>)> {
        match output {
            Output::Pcm(bytes) => self.bytes.extend(bytes),
            Output::Info(pts, count) => self.info.push_back((pts, count)),
            Output::Closed => {}
        }
        let mut runs = Vec::new();
        let mut used = 0;
        while let Some((pts, count)) = self.info.front_mut() {
            let take = (*count).min((self.bytes.len() - used) / 2);
            if take == 0 && *count > 0 {
                break;
            }
            let start = pts.or(self.next);
            if let Some(start) = start.filter(|s| s.unsigned_abs() < 1 << 40) {
                let samples = self.bytes[used..used + take * 2]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| i16::from_le_bytes(b))
                    .collect();
                runs.push((start, samples));
                self.next = Some(start + take as i64);
                *pts = pts.map(|p| p.saturating_add(take as i64));
            }
            used += take * 2;
            *count -= take;
            if *count == 0 {
                self.info.pop_front();
            }
        }
        self.bytes.drain(..used);
        runs
    }
}

/// Sorted, disjoint half-open sample ranges; gaps up to `FRAME_HOLE` are merged.
#[derive(Default, Debug)]
pub struct Ranges(pub Vec<(i64, i64)>);

impl Ranges {
    pub fn insert(&mut self, mut start: i64, mut end: i64) {
        if end <= start {
            return;
        }
        let first = self.0.partition_point(|r| r.1 + FRAME_HOLE < start);
        let mut last = first;
        while last < self.0.len() && self.0[last].0 <= end + FRAME_HOLE {
            start = start.min(self.0[last].0);
            end = end.max(self.0[last].1);
            last += 1;
        }
        self.0.splice(first..last, [(start, end)]);
    }
}

/// Unprocessed audio, plus what has been processed or given up on.
#[derive(Default)]
pub struct Store {
    pub chunks: BTreeMap<i64, Vec<i16>>,
    pub processed: Ranges,
    pub skipped: Ranges,
}

impl Store {
    fn end_of(start: i64, samples: &[i16]) -> i64 {
        start + samples.len() as i64
    }

    /// Adds only the parts not already stored or processed.
    pub fn add(&mut self, start: i64, samples: &[i16], playhead: i64) {
        // Video time starts at 0 (codec priming can be slightly before it).
        let skip = (-start).clamp(0, samples.len() as i64) as usize;
        let (start, samples) = (start + skip as i64, &samples[skip..]);
        let end = Self::end_of(start, samples);
        let mut covered: Vec<(i64, i64)> = self
            .chunks
            .range(..end)
            .map(|(&s, c)| (s, Self::end_of(s, c)))
            .chain(self.processed.0.iter().copied())
            .chain(self.skipped.0.iter().copied())
            .filter(|&(s, e)| s < end && e > start)
            .collect();
        covered.sort_unstable();
        covered.push((end, end));
        let mut at = start;
        let mut bounded_left = false;
        for (from, to) in covered {
            let until = from.min(end);
            // Slivers between covered audio are re-append jitter.
            let sliver = bounded_left && from < end && until - at < 5 * JITTER;
            if until > at && !sliver {
                self.put(
                    at,
                    &samples[(at - start) as usize..(until - start) as usize],
                );
            }
            bounded_left = true;
            at = at.max(to);
        }
        self.limit(playhead, MAX_STORED);
    }

    /// Stores a run that overlaps nothing, joining neighbours. Small gaps are
    /// padded so that every sample stays at its own timestamp.
    fn put(&mut self, start: i64, samples: &[i16]) {
        let previous = self
            .chunks
            .range(..=start)
            .next_back()
            .map(|(&s, c)| (s, Self::end_of(s, c)))
            .filter(|&(_, end)| start - end <= JITTER);
        let key = match previous {
            Some((key, end)) => {
                let chunk = self.chunks.get_mut(&key).unwrap();
                chunk.resize(chunk.len() + (start - end).max(0) as usize, 0);
                chunk.extend_from_slice(samples);
                key
            }
            None => {
                self.chunks.insert(start, samples.to_vec());
                start
            }
        };
        let end = Self::end_of(key, &self.chunks[&key]);
        let next = self
            .chunks
            .range(key + 1..)
            .next()
            .map(|(&s, _)| s)
            .filter(|&s| s - end <= JITTER);
        if let Some(next) = next {
            let tail = self.chunks.remove(&next).unwrap();
            let chunk = self.chunks.get_mut(&key).unwrap();
            chunk.resize(chunk.len() + (next - end).max(0) as usize, 0);
            chunk.extend(tail);
        }
    }

    /// Copy of the stored audio in `start..end`, which must lie in one chunk.
    pub fn slice(&self, start: i64, end: i64) -> Option<&[i16]> {
        let (&key, chunk) = self.chunks.range(..=start).next_back()?;
        chunk.get((start - key) as usize..(end - key) as usize)
    }

    /// Removes `start..end` from the stored audio.
    pub fn remove(&mut self, start: i64, end: i64) {
        let keys: Vec<i64> = self.chunks.range(..end).map(|(&s, _)| s).collect();
        for key in keys {
            let stop = Self::end_of(key, &self.chunks[&key]);
            if stop <= start {
                continue;
            }
            let mut chunk = self.chunks.remove(&key).unwrap();
            if stop > end {
                let tail = chunk.split_off((end - key) as usize);
                self.chunks.insert(end, tail);
            }
            if key < start {
                chunk.truncate((start - key) as usize);
                self.chunks.insert(key, chunk);
            }
        }
    }

    /// Drops the audio farthest from the playhead until at most `max` remains.
    fn limit(&mut self, playhead: i64, max: usize) {
        let mut total: usize = self.chunks.values().map(Vec::len).sum();
        while total > max {
            let (&first, _) = self.chunks.first_key_value().unwrap();
            let (&last, tail) = self.chunks.last_key_value().unwrap();
            let last_end = Self::end_of(last, tail);
            let excess = (total - max) as i64;
            let (from, to) = if playhead - first > last_end - playhead {
                let len = self.chunks[&first].len() as i64;
                (first, first + excess.min(len))
            } else {
                let len = self.chunks[&last].len() as i64;
                (last_end - excess.min(len), last_end)
            };
            self.remove(from, to);
            total -= (to - from) as usize;
        }
    }
}

/// A running ffmpeg. Dropping it kills and reaps the process.
pub struct Decoder {
    child: Child,
    input: Option<mpsc::Sender<Vec<u8>>>,
    data_dir: PathBuf,
    pub matcher: Matcher,
    pub open_outputs: u8,
}

impl Decoder {
    pub fn spawn(
        ffmpeg: &Path,
        data_dir: &Path,
        id: u64,
        events: &Sender<Event>,
        queued: Arc<AtomicUsize>,
    ) -> io::Result<Self> {
        let mut child = Command::new(ffmpeg)
            .args(FFMPEG_ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Err(err) = children::record(data_dir, child.id(), ffmpeg) {
            eprintln!("cannot record child: {:?}", err.kind());
        }
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (input, pieces) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || write_input(stdin, pieces, &queued));
        let out = events.clone();
        thread::spawn(move || read_pcm(stdout, id, &out));
        let out = events.clone();
        thread::spawn(move || read_info(stderr, id, &out));
        Ok(Self {
            child,
            input: Some(input),
            data_dir: data_dir.to_path_buf(),
            matcher: Matcher::default(),
            open_outputs: 2,
        })
    }

    /// Never blocks; the caller accounts for the bytes in `queued`.
    pub fn write(&self, piece: Vec<u8>) {
        if let Some(input) = &self.input {
            let _ = input.send(piece);
        }
    }

    /// Lets ffmpeg drain what it has and exit.
    pub fn close_input(&mut self) {
        self.input = None;
    }

    pub fn wait(&mut self) -> Option<ExitStatus> {
        self.child.wait().ok()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = children::forget(&self.data_dir, self.child.id());
    }
}

fn write_input(mut stdin: ChildStdin, pieces: mpsc::Receiver<Vec<u8>>, queued: &AtomicUsize) {
    let mut broken = false;
    // Keeps draining after a failure so the byte count stays right.
    for piece in pieces {
        broken = broken || stdin.write_all(&piece).is_err();
        queued.fetch_sub(piece.len(), Ordering::Relaxed);
    }
}

fn read_pcm(mut stdout: impl Read, id: u64, events: &Sender<Event>) {
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(n @ 1..) = stdout.read(&mut buffer) {
        let _ = events.send(Event::Audio(id, Output::Pcm(buffer[..n].to_vec())));
    }
    let _ = events.send(Event::Audio(id, Output::Closed));
}

fn read_info(stderr: impl Read, id: u64, events: &Sender<Event>) {
    for line in BufReader::new(stderr).split(b'\n') {
        let Ok(line) = line else { break };
        if let Some((pts, count)) = parse_showinfo(&String::from_utf8_lossy(&line)) {
            let _ = events.send(Event::Audio(id, Output::Info(pts, count)));
        }
    }
    let _ = events.send(Event::Audio(id, Output::Closed));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Output {
        Output::Pcm(samples.iter().flat_map(|s| s.to_le_bytes()).collect())
    }

    fn spans(store: &Store) -> Vec<(i64, i64)> {
        store
            .chunks
            .iter()
            .map(|(&s, c)| (s, s + c.len() as i64))
            .collect()
    }

    #[test]
    fn showinfo_lines() {
        let line = "[Parsed_ashowinfo_1 @ 0x1] n:1 pts:1470 pts_time:0.091875 fmt:s16 channels:1 chlayout:mono rate:16000 nb_samples:743 checksum:445BAA4D";
        assert_eq!(parse_showinfo(line), Some((Some(1470), 743)));
        let nopts = line.replace("pts:1470 pts_time:0.091875", "pts:NOPTS pts_time:NOPTS");
        assert_eq!(parse_showinfo(&nopts), Some((None, 743)));
        assert_eq!(parse_showinfo("Stream #0:0: Audio: aac"), None);
    }

    #[test]
    fn matcher_accepts_either_order_and_split_reads() {
        let expected = vec![(100, vec![1, 2]), (102, vec![3])];
        let mut stderr_first = Matcher::default();
        assert!(stderr_first.push(Output::Info(Some(100), 2)).is_empty());
        assert!(stderr_first.push(Output::Info(None, 1)).is_empty());
        assert_eq!(stderr_first.push(pcm(&[1, 2, 3])), expected);

        let mut stdout_first = Matcher::default();
        assert!(stdout_first.push(Output::Pcm(vec![1, 0, 2])).is_empty());
        assert!(stdout_first.push(Output::Pcm(vec![0, 3, 0])).is_empty());
        let mut runs = stdout_first.push(Output::Info(Some(100), 2));
        runs.extend(stdout_first.push(Output::Info(None, 1)));
        assert_eq!(runs, expected);
    }

    #[test]
    fn ranges_merge_jitter_but_keep_real_gaps() {
        let mut r = Ranges::default();
        r.insert(0, 1000);
        r.insert(50_000, 60_000);
        r.insert(1000 + FRAME_HOLE, 20_000);
        assert_eq!(r.0, [(0, 20_000), (50_000, 60_000)]);
        r.insert(15_000, 55_000);
        assert_eq!(r.0, [(0, 60_000)]);
    }

    #[test]
    fn jitter_does_not_accumulate() {
        let mut store = Store::default();
        // Every run is stamped 5 samples late, then 5 early.
        for i in 0..200i64 {
            let at = i * 1000 + if i % 2 == 0 { 5 } else { -5 };
            store.add(at, &[i as i16; 1000], 0);
        }
        assert_eq!(spans(&store), [(5, 199 * 1000 - 5 + 1000)]);
        assert_eq!(store.slice(150_100, 150_101), Some(&[150][..]));
    }

    #[test]
    fn overlap_gaps_and_processed_audio_are_skipped() {
        let mut store = Store::default();
        store.add(-10, &[1; 110], 0);
        store.add(10_000, &[2; 1000], 0);
        assert_eq!(spans(&store), [(0, 100), (10_000, 11_000)]);
        // Re-append of everything with another value: only the hole is new.
        store.add(0, &[3; 12_000], 0);
        assert_eq!(spans(&store), [(0, 12_000)]);
        assert_eq!(store.slice(99, 101), Some(&[1, 3][..]));
        assert_eq!(store.slice(10_000, 10_001), Some(&[2][..]));

        store.remove(2000, 8000);
        store.processed.insert(2000, 8000);
        assert_eq!(spans(&store), [(0, 2000), (8000, 12_000)]);
        store.add(1000, &[4; 8000], 0);
        assert_eq!(spans(&store), [(0, 2000), (8000, 12_000)]);
    }

    #[test]
    fn the_limit_drops_the_far_end() {
        let mut store = Store::default();
        store.add(0, &[1; 1000], 0);
        store.add(100_000, &[2; 1000], 0);
        store.limit(100_000, 1500);
        assert_eq!(spans(&store), [(500, 1000), (100_000, 101_000)]);
        store.limit(0, 1000);
        assert_eq!(spans(&store), [(500, 1000), (100_000, 100_500)]);
    }
}
