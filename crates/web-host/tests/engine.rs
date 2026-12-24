//! The whole pipeline with the real engines and model: speech at known times,
//! fragmented MP4 and WebM, a timestamp offset, arbitrary append splits, a
//! forward and a backward jump. Skips when something is not installed.

use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

#[path = "../examples/wire/mod.rs"]
mod wire;

const RATE: usize = 16_000;
/// Media second of each sentence, and what is said.
/// Start second, sentence, and a word that must show up in one cue only.
const SPEECH: [(usize, &str, &str); 4] = [
    (2, "The weather is very nice today.", "weather"),
    (12, "My brother bought a new bicycle.", "bicycle"),
    (22, "We will meet at the library tomorrow.", "library"),
    (32, "Please remember to water the flowers.", "flowers"),
];
const LENGTH: usize = 40;
const OFFSET_MS: i64 = 10_000;

fn run(program: &Path, args: &[&str]) {
    let ok = Command::new(program).args(args).status().unwrap().success();
    assert!(ok, "{program:?} {args:?} failed");
}

/// Writes the speech track as raw PCM; returns when each sentence is heard.
fn speech(ffmpeg: &Path, dir: &Path) -> Vec<i64> {
    let mut track = vec![0i16; LENGTH * RATE];
    let truth = SPEECH
        .iter()
        .map(|&(at, text, _)| {
            let aiff = dir.join("say.aiff");
            let raw = dir.join("say.raw");
            run(
                Path::new("/usr/bin/say"),
                &["-v", "Samantha", "-o", aiff.to_str().unwrap(), text],
            );
            run(
                ffmpeg,
                &[
                    "-loglevel",
                    "error",
                    "-y",
                    "-i",
                    aiff.to_str().unwrap(),
                    "-ar",
                    "16000",
                    "-ac",
                    "1",
                    "-f",
                    "s16le",
                    raw.to_str().unwrap(),
                ],
            );
            let samples: Vec<i16> = fs::read(&raw)
                .unwrap()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| i16::from_le_bytes(b))
                .collect();
            let onset = samples.iter().position(|s| s.unsigned_abs() > 500).unwrap();
            track[at * RATE..at * RATE + samples.len()].copy_from_slice(&samples);
            (at * 1000 + onset / 16) as i64 + OFFSET_MS
        })
        .collect();
    let bytes: Vec<u8> = track.iter().flat_map(|s| s.to_le_bytes()).collect();
    fs::write(dir.join("track.raw"), bytes).unwrap();
    truth
}

/// Init segment, then one-second fragments.
fn encode(ffmpeg: &Path, dir: &Path, name: &str, codec: &[&str]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let out = dir.join(name);
    let raw = dir.join("track.raw");
    let mut args = vec![
        "-loglevel",
        "error",
        "-y",
        "-f",
        "s16le",
        "-ar",
        "16000",
        "-ac",
        "1",
        "-i",
        raw.to_str().unwrap(),
    ];
    args.extend(codec);
    args.push(out.to_str().unwrap());
    run(ffmpeg, &args);
    let bytes = fs::read(out).unwrap();
    let init = wire::init_len(&bytes);
    let mut starts: Vec<usize> = (init..bytes.len().saturating_sub(8))
        .filter(|&i| {
            if name.ends_with("mp4") {
                &bytes[i + 4..i + 8] == b"moof"
            } else {
                bytes[i..i + 4] == [0x1f, 0x43, 0xb6, 0x75]
            }
        })
        .collect();
    assert!(starts.len() >= 30, "{} fragments", starts.len());
    starts.push(bytes.len());
    let fragments = starts
        .windows(2)
        .map(|w| bytes[w[0]..w[1]].to_vec())
        .collect();
    (bytes[..init].to_vec(), fragments)
}

/// Appends `data` in uneven pieces.
fn append(host: &mut wire::Host, sender: &mut wire::Sender, data: &[u8]) {
    let mut at = 0;
    for size in [1usize, 4093, 137, 9001, 611].into_iter().cycle() {
        if at == data.len() {
            break;
        }
        let end = (at + size).min(data.len());
        sender.append(host, &data[at..end], OFFSET_MS as f64);
        at = end;
    }
}

/// Collects cues until `from..to` is processed.
fn until_processed(host: &wire::Host, cues: &mut Vec<(i64, i64, String)>, from: i64, to: i64) {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut processed = Value::Null;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let (_, reply) = host.replies.recv_timeout(left).unwrap_or_else(|_| {
            panic!("{from}..{to} never processed: {processed}; cues: {cues:?}")
        });
        match reply["type"].as_str() {
            Some("cues") => {
                let (a, b) = (
                    reply["from"].as_i64().unwrap(),
                    reply["to"].as_i64().unwrap(),
                );
                cues.retain(|c| c.0 < a || c.0 >= b);
                cues.extend(reply["cues"].as_array().unwrap().iter().map(|c| {
                    (
                        c["startMs"].as_i64().unwrap(),
                        c["endMs"].as_i64().unwrap(),
                        c["text"].as_str().unwrap().to_owned(),
                    )
                }));
            }
            Some("status") => {
                processed = reply["processed"].clone();
                let done = reply["processed"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r: &Value| {
                        r[0].as_i64().unwrap() <= from && r[1].as_i64().unwrap() >= to
                    });
                if done {
                    return;
                }
            }
            Some("hello") => {}
            _ => panic!("unexpected {reply}"),
        }
    }
}

#[test]
fn cues_land_where_the_speech_is() {
    let ffmpeg = tr_core::resolve_bin("ffmpeg");
    if !ffmpeg.is_file()
        || !tr_core::resolve_bin("crispasr").is_file()
        || !tr_core::default_models_state().asr_ready
        || !Path::new("/usr/bin/say").is_file()
    {
        eprintln!("SKIPPED: needs ffmpeg, crispasr, the speech model and `say`");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let truth = speech(&ffmpeg, dir.path());
    let data = tempfile::tempdir().unwrap();
    let mut host = wire::Host::start(Path::new(env!("CARGO_BIN_EXE_easytitle-host")), data.path());

    // ffmpeg's own AAC encoder can spin forever on a mostly silent track.
    let mp4: &[&str] = &[
        "-c:a",
        "aac_at",
        "-movflags",
        "frag_keyframe+empty_moov+default_base_moof",
        "-frag_duration",
        "1000000",
    ];
    let webm: &[&str] = &["-c:a", "libopus", "-cluster_time_limit", "1000"];
    for (name, codec) in [("a.mp4", mp4), ("a.webm", webm)] {
        let (init, fragments) = encode(&ffmpeg, dir.path(), name, codec);
        // Fragments are about a second long.
        let region = |a: usize, b: usize| fragments[a..b.min(fragments.len())].concat();
        let mut sender = wire::Sender::new(name);
        let mut cues = Vec::new();
        host.send(json!({
            "type": "start", "session": name, "source": "en", "mode": "original",
            "durationMs": OFFSET_MS + LENGTH as i64 * 1000,
        }));
        sender.append(&mut host, &init, OFFSET_MS as f64);
        let jump = |host: &mut wire::Host, sender: &mut wire::Sender, a: usize, b: usize| {
            host.send(json!({
                "type": "playback", "session": name,
                "mediaMs": OFFSET_MS + a as i64 * 1000, "rate": 1.0, "paused": true,
            }));
            sender.abort();
            append(host, sender, &region(a, b));
        };
        let video = |s: i64| OFFSET_MS + s * 1000;

        jump(&mut host, &mut sender, 0, 18);
        until_processed(&host, &mut cues, video(1), video(16));
        jump(&mut host, &mut sender, 30, usize::MAX);
        until_processed(&host, &mut cues, video(31), video(39));
        jump(&mut host, &mut sender, 18, 30);
        until_processed(&host, &mut cues, video(1), video(39));
        host.send(json!({"type": "stop", "session": name}));

        cues.sort();
        eprintln!("{name}: truth {truth:?}\n{name}: cues {cues:?}");
        for (&at, (_, _, word)) in truth.iter().zip(SPEECH) {
            let near: Vec<_> = cues.iter().filter(|c| (c.0 - at).abs() <= 500).collect();
            assert_eq!(
                near.len(),
                1,
                "{name}: no single cue starts at {at}: {cues:?}"
            );
            assert!(
                cues.iter().filter(|c| c.2.contains(word)).count() == 1,
                "{name}: {word:?} not exactly once: {cues:?}"
            );
        }
    }
    assert!(host.finish(), "host did not exit cleanly");
}

#[test]
fn one_llama_server_serves_every_session() {
    let ffmpeg = tr_core::resolve_bin("ffmpeg");
    if !ffmpeg.is_file()
        || !tr_core::resolve_bin("crispasr").is_file()
        || !tr_core::resolve_bin("llama-server").is_file()
        || tr_core::cached_asr(tr_core::AsrChoice::Cohere2B).is_none()
        || tr_core::cached_mt().is_none()
        || !Path::new("/usr/bin/say").is_file()
    {
        eprintln!("SKIPPED: needs the engines, both models and `say`");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    speech(&ffmpeg, dir.path());
    let data = tempfile::tempdir().unwrap();
    let mut host = wire::Host::start(Path::new(env!("CARGO_BIN_EXE_easytitle-host")), data.path());
    let webm: &[&str] = &["-c:a", "libopus", "-cluster_time_limit", "1000"];
    let (init, fragments) = encode(&ffmpeg, dir.path(), "a.webm", webm);
    let audio = [init, fragments.concat()].concat();
    // The recorded engines, as (pid, path) lines.
    let servers = || -> Vec<String> {
        fs::read_to_string(data.path().join("web-host.pid"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("llama-server"))
            .map(str::to_owned)
            .collect()
    };

    let mut seen = Vec::new();
    for name in ["one", "two"] {
        host.send(json!({"type": "start", "session": name, "source": "en", "target": "zh"}));
        append(&mut host, &mut wire::Sender::new(name), &audio);
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (_, reply) = host.replies.recv_timeout(left).expect("no translation");
            assert_ne!(reply["type"], "error", "{reply}");
            let translated = reply["session"] == name
                && reply["cues"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|c| c["translation"].is_string()));
            if translated {
                break;
            }
        }
        let now = servers();
        assert_eq!(now.len(), 1, "{now:?}");
        seen.extend(now);
    }
    assert_eq!(seen[0], seen[1], "a second llama-server was started");
    let pid = seen[0]
        .split(|c: char| !c.is_ascii_digit())
        .find(|p| !p.is_empty())
        .unwrap()
        .to_owned();
    assert!(host.finish(), "host did not exit cleanly");
    let alive = Command::new("/bin/kill")
        .args(["-0", &pid])
        .status()
        .unwrap()
        .success();
    assert!(!alive, "llama-server {pid} outlived the host");
}
