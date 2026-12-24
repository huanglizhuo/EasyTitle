//! Development driver: feeds a recorded page's appends to the real host.
//!
//!     cargo build -p web-host && cargo run -p web-host --example replay -- \
//!         <dir> [--speed N] [--seek AT:TO] [--source CODE] [--target CODE]
//!         [--mode bilingual|translation|original] [--asr 2b|nano] [--srt F] [--wav F]
//!
//! `<dir>` holds appends-index.json and appends.bin. `--seek` moves the
//! playhead to TO seconds, AT seconds after the session starts. `--wav` writes
//! the whole decoded audio, to compare with a single recognition run.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

mod wire;

struct Append {
    data: Vec<u8>,
    offset_ms: f64,
    at_ms: f64,
    /// Video time the audio reaches once this append is decoded.
    reaches_ms: f64,
}

fn load(dir: &Path) -> Vec<Append> {
    let index: Value = serde_json::from_slice(
        &fs::read(dir.join("appends-index.json")).expect("appends-index.json"),
    )
    .expect("index is not JSON");
    let bytes = fs::read(dir.join("appends.bin")).expect("appends.bin");
    let wanted = &index["selectedStreamIds"][0];
    let mut appends: Vec<&Value> = index["appends"]
        .as_array()
        .expect("appends")
        .iter()
        .filter(|a| wanted.is_null() || a["streamId"] == *wanted)
        .collect();
    appends.sort_by_key(|a| a["globalOrder"].as_u64());
    appends
        .iter()
        .map(|a| {
            let from = a["fileOffset"].as_u64().unwrap() as usize;
            let len = a["byteLength"].as_u64().unwrap() as usize;
            Append {
                data: bytes[from..from + len].to_vec(),
                offset_ms: a["timestampOffset"].as_f64().unwrap() * 1000.0,
                at_ms: a["arrivalMs"].as_f64().unwrap(),
                reaches_ms: 0.0,
            }
        })
        .collect()
}

/// Decodes each run of equal init and offset with one ffmpeg, a piece at a
/// time, to learn how far each append reaches. Returns the audio on the video
/// timeline.
fn measure(appends: &mut [Append]) -> Vec<i16> {
    let mut timeline: Vec<i16> = Vec::new();
    let mut init: Vec<u8> = Vec::new();
    let mut at = 0;
    while at < appends.len() {
        let offset = appends[at].offset_ms;
        let len = wire::init_len(&appends[at].data);
        if len > 0 {
            init = appends[at].data[..len].to_vec();
        }
        let end = (at + 1..appends.len())
            .find(|&i| {
                let data = &appends[i].data;
                let len = wire::init_len(data);
                appends[i].offset_ms != offset || (len > 0 && data[..len] != init)
            })
            .unwrap_or(appends.len());
        let mut child = Command::new(tr_core::resolve_bin("ffmpeg"))
            .args("-hide_banner -nostats -copyts -probesize 32768 -analyzeduration 0 -fflags nobuffer -i pipe:0 -map 0:a:0 -af aresample=16000,ashowinfo -ac 1 -f s16le -flush_packets 1 pipe:1".split(' '))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("ffmpeg");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let pcm = thread::spawn(move || {
            let mut all = Vec::new();
            let _ = stdout.read_to_end(&mut all);
            all
        });
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line).into_owned();
                let number = |name: &str| {
                    line.split_once(name)?
                        .1
                        .split_whitespace()
                        .next()?
                        .parse::<i64>()
                        .ok()
                };
                if let (Some(pts), Some(n)) = (number(" pts:"), number(" nb_samples:")) {
                    let _ = tx.send((pts, n));
                }
            }
        });
        let mut frames = Vec::new();
        let mut reached = 0i64;
        if len == 0 {
            stdin.write_all(&init).unwrap();
        }
        for append in &mut appends[at..end] {
            stdin.write_all(&append.data).expect("ffmpeg stopped");
            while let Ok((pts, n)) = lines.recv_timeout(Duration::from_millis(150)) {
                frames.push((pts, n));
                reached = reached.max(pts + n);
            }
            append.reaches_ms = reached as f64 / 16.0 + offset;
        }
        drop(stdin);
        frames.extend(lines.iter());
        let pcm = pcm.join().unwrap();
        let _ = child.wait();
        let mut samples = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| i16::from_le_bytes(b));
        for (pts, n) in frames {
            let start = pts + (offset * 16.0) as i64;
            for i in 0..n {
                let Some(sample) = samples.next() else { break };
                if let Ok(position) = usize::try_from(start + i) {
                    if position >= timeline.len() {
                        timeline.resize(position + 1, 0);
                    }
                    timeline[position] = sample;
                }
            }
        }
        at = end;
    }
    timeline
}

fn write_wav(path: &str, samples: &[i16]) {
    let data = samples.len() as u32 * 2;
    let mut out = Vec::new();
    out.extend(b"RIFF");
    out.extend((36 + data).to_le_bytes());
    out.extend(b"WAVEfmt ");
    for (value, bytes) in [
        (16, 4),
        (1, 2),
        (1, 2),
        (16_000, 4),
        (32_000, 4),
        (2, 2),
        (16, 2),
    ] {
        out.extend(&u32::to_le_bytes(value)[..bytes]);
    }
    out.extend(b"data");
    out.extend(data.to_le_bytes());
    out.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    fs::write(path, out).expect("cannot write the WAV");
}

fn srt_time(ms: i64) -> String {
    let (s, ms) = (ms / 1000, ms % 1000);
    format!("{:02}:{:02}:{:02},{ms:03}", s / 3600, s / 60 % 60, s % 60)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let option = |name: &str| {
        let i = args.iter().position(|a| a == name)?;
        args.get(i + 1).cloned()
    };
    let dir = args.first().expect("usage: replay <dir> [options]");
    let speed: f64 = option("--speed").map_or(1.0, |v| v.parse().expect("--speed"));
    let seek: Option<(f64, f64)> = option("--seek").map(|v| {
        let (at, to) = v.split_once(':').expect("--seek AT:TO");
        (at.parse().unwrap(), to.parse().unwrap())
    });

    let mut appends = load(Path::new(dir));
    let timeline = measure(&mut appends);
    if let Some(path) = option("--wav") {
        write_wav(&path, &timeline);
    }
    let audio_ms = timeline.len() as f64 / 16.0;
    println!(
        "{} appends, decoded timeline {:.1} s",
        appends.len(),
        audio_ms / 1000.0
    );

    let exe = std::env::current_exe().unwrap();
    let binary = exe
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("easytitle-host");
    // Own data dir: does not collide with a host the browser started.
    let data = tempfile::tempdir().unwrap();
    let mut host = wire::Host::start(&binary, data.path());
    let started = Instant::now();
    host.send(json!({
        "type": "start", "session": "replay",
        "source": option("--source").unwrap_or_else(|| "auto".into()),
        "target": option("--target").unwrap_or_else(|| "zh".into()),
        "mode": option("--mode").unwrap_or_else(|| "bilingual".into()),
        "asr": option("--asr").unwrap_or_else(|| "2b".into()),
    }));
    let translating = option("--mode").is_none_or(|m| m != "original");
    let mut sender = wire::Sender::new("replay");

    let first_arrival = appends.first().map_or(0.0, |a| a.at_ms);
    let mut sent: Vec<(Instant, f64)> = Vec::new();
    // start, end, text, translation
    let mut cues: Vec<(i64, i64, String, Option<String>)> = Vec::new();
    // When each text first arrived, to time its translation.
    let mut seen: Vec<(i64, String, Instant)> = Vec::new();
    let mut first_translation = None;
    let mut translation_latencies: Vec<f64> = Vec::new();
    // Translation after its own original.
    let mut translation_delays: Vec<f64> = Vec::new();
    let mut latencies: Vec<f64> = Vec::new();
    // Cues that arrived after the playhead had passed their start.
    let mut late = Vec::new();
    let (mut processed, mut phase) = (json!([]), String::new());
    let mut first_cue = None;
    let mut origin = (started, 0.0);
    let mut seeked = false;
    let mut last_playback = None::<Instant>;
    let mut last_change = Instant::now();
    loop {
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        while let Some(append) = appends.get(sent.len())
            && (append.at_ms - first_arrival) / speed <= elapsed
        {
            sender.append(&mut host, &append.data, append.offset_ms);
            sent.push((Instant::now(), append.reaches_ms));
            last_change = Instant::now();
        }
        let jump = seek.filter(|&(at, _)| !seeked && elapsed >= at * 1000.0);
        if let Some((_, to)) = jump {
            println!("-- seek to {to} s at {:.1} s", elapsed / 1000.0);
            origin = (Instant::now(), to * 1000.0);
            seeked = true;
        }
        if jump.is_some() || last_playback.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            let media_ms = origin.1 + origin.0.elapsed().as_secs_f64() * 1000.0 * speed;
            host.send(json!({
                "type": "playback", "session": "replay", "mediaMs": media_ms,
                "rate": speed, "paused": false,
            }));
            last_playback = Some(Instant::now());
        }
        if let Ok((when, reply)) = host.replies.recv_timeout(Duration::from_millis(20)) {
            let since = when.duration_since(started).as_secs_f64();
            match reply["type"].as_str() {
                Some("cues") => {
                    let (from, to) = (
                        reply["from"].as_i64().unwrap(),
                        reply["to"].as_i64().unwrap(),
                    );
                    println!("[{since:7.2}s] cues for {from}..{to}");
                    let old: Vec<_> = cues
                        .iter()
                        .filter(|c| c.0 >= from && c.0 < to)
                        .cloned()
                        .collect();
                    cues.retain(|c| c.0 < from || c.0 >= to);
                    for cue in reply["cues"].as_array().unwrap() {
                        let start = cue["startMs"].as_i64().unwrap();
                        let end = cue["endMs"].as_i64().unwrap();
                        let text = cue["text"].as_str().unwrap().to_owned();
                        let translation = cue["translation"].as_str().map(str::to_owned);
                        let arrived = sent.iter().find(|s| s.1 >= end as f64 - 200.0);
                        let latency = arrived
                            .or(sent.last())
                            .map_or(0.0, |s| when.duration_since(s.0).as_secs_f64());
                        let known = seen.iter().find(|s| s.0 == start && s.1 == text);
                        if known.is_none() {
                            println!(
                                "    {} --> {}  (+{latency:.1}s) {text}",
                                srt_time(start),
                                srt_time(end)
                            );
                            let playhead = origin.1
                                + when.saturating_duration_since(origin.0).as_secs_f64()
                                    * 1000.0
                                    * speed;
                            if (start as f64) < playhead {
                                late.push(((playhead - start as f64) / 100.0).round() / 10.0);
                            }
                            first_cue.get_or_insert(since);
                            latencies.push(latency);
                            seen.push((start, text.clone(), when));
                        }
                        let translated = old.iter().any(|c| c.0 == start && c.3.is_some());
                        if let Some(translation) = &translation
                            && !translated
                        {
                            let original = seen.iter().find(|s| s.0 == start && s.1 == text);
                            let delay = original.map_or(0.0, |s| (when - s.2).as_secs_f64());
                            println!(
                                "    {}  (+{latency:.1}s, {delay:.1}s after text) => {translation}",
                                srt_time(start)
                            );
                            first_translation.get_or_insert(since);
                            translation_latencies.push(latency);
                            translation_delays.push(delay);
                        }
                        cues.push((start, end, text, translation));
                    }
                    last_change = Instant::now();
                }
                Some("status") => {
                    phase = reply["phase"].as_str().unwrap().to_owned();
                    processed = reply["processed"].clone();
                    last_change = Instant::now();
                }
                Some("hello") => {}
                _ => println!("[{since:7.2}s] {reply}"),
            }
            if reply["type"] == "error" {
                break;
            }
        }
        // The first translation waits for the engine to load.
        let wait = if translating && cues.iter().any(|c| c.3.is_none()) {
            30
        } else {
            6
        };
        let quiet = last_change.elapsed() >= Duration::from_secs(wait);
        if sent.len() == appends.len() && phase == "idle" && quiet {
            break;
        }
        if last_change.elapsed() >= Duration::from_secs(90) && sent.len() == appends.len() {
            println!("giving up: nothing new for 90 s");
            break;
        }
    }
    host.send(json!({"type": "stop", "session": "replay"}));
    assert!(host.finish(), "host did not exit cleanly");

    cues.sort_by_key(|c| c.0);
    println!("decoded audio: {:.1} s", audio_ms / 1000.0);
    println!("processed (ms): {processed}");
    let mut at = 0;
    let mut gaps = Vec::new();
    for range in processed.as_array().unwrap() {
        let (from, to) = (range[0].as_i64().unwrap(), range[1].as_i64().unwrap());
        if from - at > 100 {
            gaps.push((at, from));
        }
        at = to;
    }
    if audio_ms as i64 - at > 100 {
        gaps.push((at, audio_ms as i64));
    }
    println!("unprocessed gaps (ms): {gaps:?}");
    let summary = |mut list: Vec<f64>| {
        list.sort_by(f64::total_cmp);
        let pick = |q: f64| {
            let i = (list.len().saturating_sub(1) as f64 * q) as usize;
            list.get(i).copied().unwrap_or(f64::NAN)
        };
        format!(
            "median {:.1} s, p90 {:.1} s, max {:.1} s",
            pick(0.5),
            pick(0.9),
            pick(1.0)
        )
    };
    if let Some(first) = first_cue {
        println!(
            "first cue after {first:.1} s; arrival-to-cue latency {}; {} cues",
            summary(latencies),
            cues.len()
        );
    }
    if let Some(first) = first_translation {
        println!(
            "first translation after {first:.1} s; arrival-to-translation latency {}; after its text {}; {} of {} cues translated",
            summary(translation_latencies),
            summary(translation_delays),
            cues.iter().filter(|c| c.3.is_some()).count(),
            cues.len()
        );
    }
    println!("cues behind the playhead on arrival (s behind): {late:?}");
    if let Some(path) = option("--srt") {
        let srt: String = cues
            .iter()
            .enumerate()
            .map(|(i, (start, end, text, translation))| {
                let second = translation
                    .as_ref()
                    .map_or(String::new(), |t| format!("{t}\n"));
                format!(
                    "{}\n{} --> {}\n{text}\n{second}\n",
                    i + 1,
                    srt_time(*start),
                    srt_time(*end)
                )
            })
            .collect();
        fs::write(path, srt).expect("cannot write the SRT");
    }
}
