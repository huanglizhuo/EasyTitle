use std::sync::{Mutex, mpsc};

use super::*;

const S: i64 = SEC;

struct Rig {
    session: Session,
    events: mpsc::Receiver<Event>,
    out: Vec<Outgoing>,
    languages: Arc<Mutex<Vec<String>>>,
    work: mpsc::Receiver<Work>,
    _data: tempfile::TempDir,
}

/// A session whose recogniser is `text(call)`: cues as (start, end, text) in
/// ms, or an error.
fn rig(
    source: &'static str,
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
    let (translator, work) = mpsc::channel();
    let options = Options {
        id: "s".into(),
        source,
        target: "zh",
        translate: true,
        asr: AsrChoice::Cohere2B,
        duration_ms: None,
        live: false,
    };
    let session = Session::new(
        options,
        "/usr/bin/true".into(),
        data.path().into(),
        recognize,
        translator,
        tx,
    )
    .unwrap();
    Rig {
        session,
        events,
        out: Vec::new(),
        languages,
        work,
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

impl Rig {
    /// The sentence sent to the translator by the next tick, if any.
    fn request(&mut self) -> Option<Request> {
        self.session.tick(&mut self.out);
        match self.work.try_recv() {
            Ok(Work::Translate(request)) => Some(request),
            _ => None,
        }
    }

    fn answer(&mut self, request: &Request, translation: &str) {
        self.session
            .translated(request.id, Ok(translation.into()), &mut self.out);
    }

    /// Each `cues` message as (from, to, translations).
    fn translations(&mut self) -> Vec<(i64, i64, Vec<Option<String>>)> {
        self.out
            .drain(..)
            .filter_map(|m| match m {
                Outgoing::Cues { from, to, cues, .. } => {
                    Some((from, to, cues.into_iter().map(|c| c.translation).collect()))
                }
                _ => None,
            })
            .collect()
    }

    /// Recognises everything added, leaving translation for later.
    fn recognise(&mut self) {
        let translate = std::mem::replace(&mut self.session.translate, false);
        while self.start().is_some() {
            self.finish();
        }
        self.session.translate = translate;
        self.out.clear();
    }
}

fn some(texts: &[&str]) -> Vec<Option<String>> {
    texts.iter().map(|&t| Some(t.to_owned())).collect()
}

#[test]
fn a_sentence_is_translated_once_and_split_over_its_cues() {
    let mut rig = rig("en", |_| {
        Some(vec![
            (0, 1000, "One."),
            (1000, 2000, "Two."),
            (2000, 4000, "This is"),
            (4000, 6000, "three."),
        ])
    });
    rig.add(0, 8);
    rig.start();
    // The text goes out before any translation.
    rig.finish();
    assert_eq!(rig.translations(), [(0, 8000, vec![None; 4])]);

    let first = rig.request().unwrap();
    assert_eq!((first.text.as_str(), first.target), ("One.", "zh"));
    assert!(first.background.is_empty() && first.previous.is_none());
    assert!(rig.request().is_none(), "one at a time");
    rig.answer(&first, "一。");
    let second = rig.request().unwrap();
    assert_eq!(second.background, ["One."]);
    assert_eq!(second.previous.as_deref(), Some("一。"));
    rig.answer(&second, "二。");
    let third = rig.request().unwrap();
    assert_eq!(third.text, "This is three.");
    assert_eq!(third.background, ["One.", "Two."]);
    rig.out.clear();
    rig.answer(&third, "这是第一部分，这是三。");
    // The same range again.
    assert_eq!(
        rig.translations(),
        [(
            0,
            8000,
            some(&["一。", "二。", "这是第一部分，", "这是三。"])
        )]
    );
    assert!(rig.request().is_none());
}

#[test]
fn translation_starts_at_the_playhead_and_skips_the_target_language() {
    let mut rig = rig("en", |_| Some(vec![(0, 1000, "Here.")]));
    rig.add(0, 8);
    rig.add(100, 108);
    rig.session.playback(0.0, 1.0, true);
    rig.recognise();
    rig.session.playback(100_000.0, 1.0, true);
    let request = rig.request().unwrap();
    rig.answer(&request, "这里。");
    let (from, ..) = rig.translations().pop().unwrap();
    assert_eq!(from, 100_000);

    let mut same = self::rig("zh", |_| Some(vec![(0, 1000, "你好。")]));
    same.add(0, 8);
    same.start();
    same.finish();
    assert_eq!(same.translations(), [(0, 8000, vec![None])]);
    assert!(same.request().is_none());
}

#[test]
fn results_for_replaced_cues_an_old_target_or_an_old_session_are_dropped() {
    let mut rig = rig("en", |_| Some(vec![(0, 1000, "One.")]));
    rig.add(0, 8);
    rig.recognise();
    let replaced = rig.request().unwrap();
    let line = Line {
        start_ms: 0,
        end_ms: 1000,
        text: "Won.".into(),
        translation: None,
    };
    rig.session.publish(0, 8000, vec![line], "en", &mut rig.out);
    rig.out.clear();
    rig.answer(&replaced, "一。");
    assert!(rig.translations().is_empty());

    let old_target = rig.request().unwrap();
    assert_eq!(old_target.text, "Won.");
    rig.session.set_translation("ja", true, &mut rig.out);
    rig.answer(&old_target, "赢了。");
    assert!(rig.translations().is_empty());

    // A job this session never sent.
    let pending = rig.request().unwrap();
    rig.session
        .translated(pending.id + 1000, Ok("x".into()), &mut rig.out);
    assert!(rig.translations().is_empty());
    rig.answer(&pending, "勝った。");
    assert_eq!(rig.translations().len(), 1);
}

#[test]
fn a_failed_sentence_stays_untranslated_and_a_dead_engine_is_reported_once() {
    let mut rig = rig("en", |_| {
        Some(vec![(0, 1000, "One."), (1000, 2000, "Two.")])
    });
    rig.add(0, 8);
    rig.recognise();
    let first = rig.request().unwrap();
    rig.session
        .translated(first.id, Err(Failure::Sentence), &mut rig.out);
    let second = rig.request().unwrap();
    assert_eq!(second.text, "Two.");
    rig.out.clear();
    rig.session
        .translated(second.id, Err(Failure::Start), &mut rig.out);
    assert!(matches!(
        rig.out.as_slice(),
        [Outgoing::Error {
            code: "TRANSLATE_FAILED",
            retryable: true,
            ..
        }]
    ));
    rig.session.set_translation("ja", true, &mut rig.out);
    assert!(rig.request().is_none());
}

#[test]
fn configure_changes_target_mode_source_and_model() {
    let mut rig = rig("auto", |_| Some(vec![(0, 100, "こんにちは。")]));
    rig.session.set_translation("zh", false, &mut rig.out);
    rig.add(0, 120);
    for _ in 0..2 {
        rig.start();
        rig.finish();
    }
    assert!(rig.request().is_none(), "mode original");
    assert_eq!(rig.session.locked_language, Some("ja"));

    rig.session.set_translation("zh", true, &mut rig.out);
    let request = rig.request().unwrap();
    rig.answer(&request, "你好。");
    rig.out.clear();
    // Stopping translation keeps what there is.
    rig.session.set_translation("zh", false, &mut rig.out);
    assert!(rig.out.is_empty() && rig.request().is_none());

    // Another target: the old language is taken back, then redone.
    rig.session.set_translation("en", true, &mut rig.out);
    let cleared = rig.translations();
    assert_eq!(cleared.len(), 1);
    assert!(cleared[0].2.iter().all(Option::is_none));
    assert_eq!(rig.request().unwrap().target, "en");

    // A new source drops the lock and applies to the next chunk.
    // The chunk already running keeps the old one.
    rig.start();
    rig.session.set_source("ko");
    assert_eq!(rig.session.locked_language, None);
    rig.finish();
    assert_eq!(rig.session.locked_language, None);
    rig.start();
    rig.finish();
    assert_eq!(rig.languages.lock().unwrap().last().unwrap(), "ko");

    let calls = Arc::new(AtomicUsize::new(0));
    let used = calls.clone();
    rig.session.set_asr(
        AsrChoice::CohereNano,
        Arc::new(move |_, _, _| {
            used.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        }),
    );
    let before = rig.session.entries.len();
    rig.start();
    rig.finish();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(rig.session.entries.len(), before, "old cues are kept");
}

#[test]
fn behind_after_ten_seconds_without_the_next_three() {
    let mut rig = rig("en", |_| Some(Vec::new()));
    let tick = |rig: &mut Rig| {
        rig.session.tick(&mut rig.out);
        rig.session.behind
    };
    let ago = |rig: &mut Rig| {
        rig.session.behind_since = rig.session.behind_since.map(|t| t - BEHIND_AFTER);
    };
    // Not while paused.
    rig.session.playback(50_000.0, 1.0, true);
    tick(&mut rig);
    assert!(rig.session.behind_since.is_none());

    rig.session.playback(50_000.0, 1.0, false);
    assert!(!tick(&mut rig));
    ago(&mut rig);
    assert!(tick(&mut rig));

    // A seek starts over.
    rig.session.playback(200_000.0, 1.0, false);
    assert!(!tick(&mut rig));
    ago(&mut rig);
    assert!(tick(&mut rig));

    rig.session.ready.insert(199 * S, 220 * S);
    assert!(!tick(&mut rig));
    rig.session.status = None;
    rig.out.clear();
    rig.session.tick(&mut rig.out);
    assert!(matches!(
        rig.out.as_slice(),
        [Outgoing::Status {
            behind: false,
            prepared_ms: Some(220_000),
            language: Some("en"),
            ..
        }]
    ));
}

#[test]
fn a_live_session_is_never_behind_and_cuts_no_long_chunks() {
    let mut rig = rig("en", |_| Some(vec![(0, 100, "a.")]));
    rig.session.live = true;
    rig.add(0, 8);
    assert_eq!(rig.start(), Some((0, 8)));
    rig.finish();
    // Continuing speech would otherwise wait for up to 25 seconds.
    rig.add(8, 16);
    assert_eq!(rig.start(), Some((8, 16)));
    rig.finish();
    rig.session.playback(60_000.0, 1.0, false);
    rig.session.tick(&mut rig.out);
    assert!(rig.session.behind_since.is_none() && !rig.session.behind);
}

#[test]
fn a_live_session_ignores_the_length_it_started_with() {
    let mut rig = rig("en", |_| Some(vec![(0, 100, "a.")]));
    rig.session.live = true;
    // A recorded video that was still loading when the session began.
    rig.session.duration = Some(4 * S);
    rig.add(0, 4);
    assert_eq!(rig.start(), None, "waits for a full chunk");
}

fn line(start_ms: i64, text: &str, translation: Option<&str>) -> Line {
    Line {
        start_ms,
        end_ms: start_ms + 1000,
        text: text.into(),
        translation: translation.map(str::to_owned),
    }
}

impl Rig {
    fn give(&mut self, from: i64, to: i64, lines: Vec<Line>) {
        self.session
            .provided(from, to, lines, Some("en"), &mut self.out);
    }
}

#[test]
fn a_given_range_is_never_recognised() {
    let mut rig = rig("en", |_| Some(vec![(0, 100, "heard.")]));
    rig.add(0, 90);
    rig.give(0, 30_000, vec![line(1000, "Given.", None)]);
    assert_eq!(rig.published(), [(0, 30_000, vec!["Given.".into()])]);
    // Queued audio went, later audio is dropped, the rest is recognised.
    rig.add(10, 20);
    let (from, _) = rig.start().unwrap();
    assert_eq!(from, 30);

    let mut all = self::rig("en", |_| Some(Vec::new()));
    all.give(0, 60_000, Vec::new());
    all.add(0, 60);
    assert_eq!(all.start(), None);
    assert!(all.languages.lock().unwrap().is_empty());
}

#[test]
fn given_translations_are_kept_and_the_missing_ones_made() {
    let mut rig = rig("en", |_| None);
    rig.give(
        0,
        10_000,
        vec![line(0, "One.", Some("一。")), line(2000, "Two.", None)],
    );
    assert_eq!(
        rig.translations(),
        [(0, 10_000, vec![Some("一。".into()), None])]
    );
    let request = rig.request().unwrap();
    assert_eq!(request.text, "Two.");
    rig.answer(&request, "二。");
    assert_eq!(rig.translations(), [(0, 10_000, some(&["一。", "二。"]))]);
    assert!(rig.request().is_none());
}

#[test]
fn given_cues_go_back_in_pieces_of_a_minute_and_of_bounded_size() {
    let mut rig = rig("en", |_| None);
    let lines = vec![line(1000, "a.", None), line(150_000, "b.", None)];
    rig.give(0, 160_000, lines);
    assert_eq!(
        rig.published(),
        [
            (0, 60_000, vec!["a.".into()]),
            (60_000, 120_000, vec![]),
            (120_000, 160_000, vec!["b.".into()]),
        ]
    );

    let long = "字".repeat(2000);
    let lines: Vec<Line> = (0..100).map(|i| line(i * 100, &long, None)).collect();
    rig.give(0, 10_000, lines);
    let sent = rig.published();
    assert!(sent.len() > 1);
    assert_eq!(sent.iter().map(|p| p.2.len()).sum::<usize>(), 100);
    assert!(sent.windows(2).all(|p| p[0].1 == p[1].0));
    for (_, _, texts) in &sent {
        assert!(texts.iter().map(String::len).sum::<usize>() <= PIECE_BYTES);
    }
    // A pile at one millisecond is cut to fit, not sent as one huge message.
    let lines: Vec<Line> = (0..100).map(|_| line(5, &long, None)).collect();
    rig.give(0, 10_000, lines);
    let sent = rig.published();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].2.len() < 30);
}

#[test]
fn translation_stays_within_five_minutes_of_the_playhead() {
    let mut rig = rig("en", |_| None);
    let lines = vec![
        line(0, "Start.", None),
        line(600_000, "Middle.", None),
        line(1_200_000, "End.", None),
    ];
    rig.give(0, 1_300_000, lines);
    let first = rig.request().unwrap();
    assert_eq!(first.text, "Start.");
    rig.answer(&first, "开头。");
    assert!(rig.request().is_none(), "ten minutes away");
    rig.session.playback(1_000_000.0, 1.0, true);
    assert_eq!(rig.request().unwrap().text, "End.");
}

#[test]
fn a_running_job_is_cancelled_only_if_wholly_inside_given_cues() {
    let mut rig = rig("en", |_| {
        Some(vec![(0, 1000, "heard."), (6000, 7000, "late.")])
    });
    rig.add(0, 8);
    rig.add(100, 140);
    assert_eq!(rig.start(), Some((0, 8)));
    let cancel = rig.session.job.as_ref().unwrap().cancel.clone();
    rig.give(0, 5000, vec![line(0, "given.", None)]);
    assert!(!cancel.load(Ordering::Relaxed), "reaches outside");
    rig.out.clear();
    rig.finish();
    // Only what lies outside the given range is published.
    assert_eq!(rig.published(), [(5000, 8000, vec!["late.".into()])]);

    assert_eq!(rig.start(), Some((100, 108)));
    let cancel = rig.session.job.as_ref().unwrap().cancel.clone();
    rig.give(90_000, 150_000, vec![line(100_000, "given.", None)]);
    assert!(cancel.load(Ordering::Relaxed));
    rig.out.clear();
    // Its result came too late to stop: still dropped.
    rig.finish();
    assert_eq!(rig.published(), []);
    assert_eq!(rig.session.failures, 0);
}
