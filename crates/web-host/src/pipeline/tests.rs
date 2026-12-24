use std::sync::{Mutex, mpsc};

use super::*;

const S: i64 = SEC;

struct Rig {
    session: Session,
    events: mpsc::Receiver<Event>,
    out: Vec<Outgoing>,
    languages: Arc<Mutex<Vec<String>>>,
    _data: tempfile::TempDir,
}

/// A session whose recogniser is `text(call)`: cues as (start, end, text) in
/// ms, or an error.
fn rig(
    source: &str,
    text: impl Fn(usize) -> Option<Vec<(u64, u64, &'static str)>> + Send + Sync + 'static,
) -> Rig {
    let (tx, events) = mpsc::channel();
    let data = tempfile::tempdir().unwrap();
    let languages: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = languages.clone();
    let recognize: Recognize = Arc::new(move |_, language, cancel| {
        let call = {
            let mut seen = seen.lock().unwrap();
            seen.push(language.to_owned());
            seen.len() - 1
        };
        // "slow" calls run until cancelled.
        let Some(cues) = text(call) else {
            anyhow::bail!("engine failed");
        };
        if cues.first().is_some_and(|c| c.2 == "slow") {
            while !cancel.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
            anyhow::bail!("cancelled");
        }
        Ok(cues
            .into_iter()
            .map(|(start_ms, end_ms, text)| Cue {
                start_ms,
                end_ms,
                text: text.into(),
                translation: None,
            })
            .collect())
    });
    let session = Session::new(
        "s".into(),
        source.into(),
        None,
        "/usr/bin/true".into(),
        data.path().into(),
        recognize,
        tx,
    )
    .unwrap();
    Rig {
        session,
        events,
        out: Vec::new(),
        languages,
        _data: data,
    }
}

impl Rig {
    fn add(&mut self, from: i64, to: i64) {
        let samples = vec![1000; ((to - from) * S) as usize];
        self.session.store.add(from * S, &samples, 0);
        self.session.heard = true;
        self.session.last_audio = Instant::now();
    }

    /// Starts the next job, if any, and returns its range in whole seconds.
    fn start(&mut self) -> Option<(i64, i64)> {
        self.session.tick(&mut self.out);
        self.session.job.as_ref().map(|j| (j.start / S, j.end / S))
    }

    fn finish(&mut self) {
        loop {
            match self.events.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::Asr(id, result) => {
                    return self.session.recognised(id, result, &mut self.out);
                }
                _ => continue,
            }
        }
    }

    fn published(&mut self) -> Vec<(i64, i64, Vec<String>)> {
        self.out
            .drain(..)
            .filter_map(|m| match m {
                Outgoing::Cues { from, to, cues, .. } => {
                    Some((from, to, cues.into_iter().map(|c| c.text).collect()))
                }
                _ => None,
            })
            .collect()
    }
}

#[test]
fn forward_from_the_playhead_then_backfill() {
    let mut rig = rig("en", |_| Some(vec![(0, 100, "a.")]));
    rig.add(0, 40);
    rig.add(100, 108);
    rig.session.playback(100_000.0, 1.0, true);
    assert_eq!(rig.start(), Some((100, 108)));
    rig.finish();
    // Nothing ahead any more: the nearest audio behind.
    let (from, to) = rig.start().unwrap();
    assert_eq!(from, 0);
    assert!(to <= 8);
}

#[test]
fn far_behind_the_playhead_skips_ahead_and_backfills() {
    let mut rig = rig("en", |_| Some(vec![(0, 100, "a.")]));
    rig.add(0, 60);
    rig.session.playback(30_000.0, 1.0, true);
    assert_eq!(rig.start(), Some((28, 36)));
}

#[test]
fn waits_for_a_whole_chunk_when_the_playhead_is_far() {
    let mut rig = rig("en", |_| Some(Vec::new()));
    rig.add(100, 104);
    assert_eq!(rig.start(), None);
    // A player between two segments: still waiting while the playhead is far.
    rig.session.last_audio = Instant::now() - STALE_NEAR;
    assert_eq!(rig.start(), None);
    rig.session.last_audio = Instant::now() - STALE;
    assert_eq!(rig.start(), Some((100, 104)));
    rig.finish();
    // Silence is processed, with no cues.
    assert_eq!(rig.published(), [(100_000, 104_000, vec![])]);
    assert!(rig.session.store.chunks.is_empty());
}

#[test]
fn seek_cancels_only_unrelated_work_once_there_is_audio() {
    let mut rig = rig("en", |call| {
        Some(vec![(0, 100, if call == 0 { "slow" } else { "b." })])
    });
    rig.add(0, 10);
    assert_eq!(rig.start(), Some((0, 8)));
    let cancel = rig.session.job.as_ref().unwrap().cancel.clone();
    rig.session.playback(5_000.0, 1.0, true);
    rig.start();
    assert!(!cancel.load(Ordering::Relaxed));
    rig.session.playback(200_000.0, 1.0, true);
    rig.start();
    assert!(!cancel.load(Ordering::Relaxed), "nothing to do there yet");
    rig.add(200, 208);
    rig.start();
    assert!(cancel.load(Ordering::Relaxed));
    rig.finish();
    assert_eq!(rig.published(), []);
    assert_eq!(rig.session.failures, 0);
    assert_eq!(rig.start(), Some((200, 208)));
    rig.finish();
    // The cancelled audio was not lost.
    assert_eq!(rig.start(), Some((0, 8)));
}

#[test]
fn an_unfinished_sentence_is_held_back_and_merged() {
    let mut rig = rig("en", |call| {
        Some(match call {
            0 => vec![(0, 2000, "One."), (3000, 7900, "two and")],
            _ => vec![(200, 9000, "two and a half.")],
        })
    });
    rig.add(100, 140);
    rig.session.playback(90_000.0, 1.0, true);
    rig.start();
    rig.finish();
    assert_eq!(rig.published(), [(100_000, 102_800, vec!["One.".into()])]);
    // Next chunk begins just before the held cue.
    assert_eq!(rig.session.carry.unwrap().0, 102_800 * PER_MS);
    rig.start();
    assert_eq!(rig.session.job.as_ref().unwrap().start, 102_800 * PER_MS);
    rig.finish();
    let got = rig.published();
    assert_eq!(got[0].0, 102_800);
    assert_eq!(got[0].2, ["two and a half."]);
    assert_eq!(rig.session.carry, None);
}

#[test]
fn a_held_sentence_about_to_be_needed_is_published_then_replaced() {
    let mut rig = rig("en", |_| {
        Some(vec![(0, 2000, "One."), (3000, 7900, "two and")])
    });
    rig.add(0, 40);
    rig.start();
    rig.finish();
    assert_eq!(
        rig.published(),
        [(0, 8000, vec!["One.".into(), "two and".into()])]
    );
    assert_eq!(rig.session.carry.unwrap().0, 2800 * PER_MS);
    assert_eq!(rig.session.store.processed.0, [(0, 2800 * PER_MS)]);
}

#[test]
fn a_chunk_ending_inside_a_word_leaves_it_to_the_next() {
    let mut rig = rig("en", |_| Some(vec![(0, 5000, "One.")]));
    let mut samples = vec![1000; 8 * S as usize];
    // A pause at 7.0-7.4 s, then a word the 8 s cut goes through.
    samples[7 * S as usize..(7 * S + 2 * S / 5) as usize].fill(0);
    rig.session.store.add(0, &samples, 0);
    rig.session.heard = true;
    assert_eq!(rig.start(), Some((0, 8)));
    rig.finish();
    let next = rig.session.store.processed.0[0].1;
    assert!((7 * S..7 * S + S / 2).contains(&next), "{next}");
    assert_eq!(rig.published()[0].1, next / PER_MS);
    // The rest waits for the audio that follows, then starts the next chunk.
    assert_eq!(rig.start(), None);
    rig.add(8, 40);
    rig.start();
    assert_eq!(rig.session.job.as_ref().unwrap().start, next);
}

#[test]
fn a_cue_stretched_over_a_pause_starts_with_the_sound() {
    let mut rig = rig("en", |_| Some(vec![(10, 1980, "One.")]));
    let mut samples = vec![1000; 8 * S as usize];
    samples[..2 * S as usize].fill(0);
    rig.session.store.add(0, &samples, 0);
    rig.session.heard = true;
    rig.start();
    rig.finish();
    let Some(Outgoing::Cues { cues, .. }) =
        rig.out.iter().find(|m| matches!(m, Outgoing::Cues { .. }))
    else {
        panic!("no cues");
    };
    let (start, end) = (cues[0].start_ms, cues[0].end_ms);
    assert!((1950..=2000).contains(&start), "{start}");
    assert_eq!(end, start + 1970);
}

#[test]
fn retry_once_then_skip_and_three_in_a_row_end_the_session() {
    let mut rig = rig("en", |_| None);
    rig.add(0, 40);
    for failed in 1..=3 {
        rig.start();
        let range = rig.session.job.as_ref().map(|j| (j.start, j.end)).unwrap();
        rig.finish();
        rig.start();
        assert_eq!(
            rig.session.job.as_ref().map(|j| (j.start, j.end)),
            Some(range)
        );
        rig.finish();
        assert_eq!(rig.session.failures, failed);
    }
    assert!(rig.session.failed);
    assert!(rig.session.store.processed.0.is_empty());
    assert!(rig.out.iter().any(|m| matches!(
        m,
        Outgoing::Error {
            code: "ENGINE_FAILED",
            ..
        }
    )));
}

#[test]
fn auto_language_locks_after_two_equal_detections() {
    let mut rig = rig("auto", |call| {
        let text = [
            "こんにちは。",
            "Hello.",
            "こんにちは。",
            "こんにちは。",
            "Hello.",
        ];
        Some(vec![(0, 100, text[call])])
    });
    rig.add(0, 120);
    for _ in 0..5 {
        rig.start();
        rig.finish();
    }
    assert_eq!(
        *rig.languages.lock().unwrap(),
        ["auto", "auto", "auto", "auto", "ja"]
    );
}

#[test]
fn a_seq_gap_asks_for_a_resend_and_old_streams_are_ignored() {
    let mut rig = rig("en", |_| Some(Vec::new()));
    rig.session.media(3, 1, 0.0, vec![0], &mut rig.out);
    assert!(matches!(
        rig.out.as_slice(),
        [Outgoing::Resend { stream: 3, .. }]
    ));
    rig.out.clear();
    // The dropped stream and anything older stay ignored.
    rig.session.media(3, 2, 0.0, vec![0], &mut rig.out);
    rig.session.media(2, 0, 0.0, vec![0], &mut rig.out);
    assert!(rig.out.is_empty() && rig.session.decoders.is_empty());
    rig.session.media(4, 0, 0.0, vec![0], &mut rig.out);
    assert_eq!(rig.session.decoders.len(), 1);
}

#[test]
fn timestamp_offset_places_audio_in_video_time() {
    let mut rig = rig("en", |_| Some(Vec::new()));
    rig.session.media(1, 0, 90_000.0, vec![0], &mut rig.out);
    let id = *rig.session.decoders.keys().next().unwrap();
    rig.session
        .audio(id, Output::Info(Some(1600), 4), &mut rig.out);
    rig.session.audio(id, Output::Pcm(vec![1; 8]), &mut rig.out);
    let starts: Vec<i64> = rig.session.store.chunks.keys().copied().collect();
    assert_eq!(starts, [90_000 * PER_MS + 1600]);
}

#[test]
fn status_reports_phase_and_merged_ranges_at_most_once_a_second() {
    let mut rig = rig("en", |_| Some(Vec::new()));
    let status = |out: &mut Vec<Outgoing>| {
        out.drain(..)
            .filter_map(|m| match m {
                Outgoing::Status {
                    phase, processed, ..
                } => Some((phase, processed)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    rig.session.tick(&mut rig.out);
    assert_eq!(status(&mut rig.out), [("waiting", vec![])]);
    rig.add(0, 8);
    rig.start();
    rig.finish();
    rig.session.tick(&mut rig.out);
    assert_eq!(status(&mut rig.out), []);
    rig.session.status_at -= Duration::from_secs(1);
    rig.session.tick(&mut rig.out);
    assert_eq!(status(&mut rig.out), [("idle", vec![(0, 8000)])]);
}
