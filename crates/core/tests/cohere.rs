// Captured with CrispASR 0.8.60, cohere_v2 Q8_0 and the synthetic voices in smoke-macos.sh.
use tr_core::{
    Format, Mode,
    subtitle::{parse_asr, render},
};

#[test]
fn word_offsets_are_milliseconds_and_pause_boundaries_survive() {
    let cues = parse_asr(include_str!("fixtures/en.json")).unwrap();
    assert_eq!(cues[0].text, "Welcome to the mountains.");
    assert_eq!((cues[0].start_ms, cues[0].end_ms), (20, 1300));
    assert_eq!(cues[1].start_ms, 1510);
    assert_eq!(cues.last().unwrap().end_ms, 6320);
    let srt = render(&cues, Mode::Original, Format::Srt).unwrap();
    assert!(srt.contains("00:00:00,020 --> 00:00:01,300"));
    assert!(srt.contains("beautiful lake."));
}

#[test]
fn cjk_characters_and_punctuation_survive_without_added_spaces() {
    for json in [
        include_str!("fixtures/zh.json"),
        include_str!("fixtures/ja.json"),
    ] {
        let expected = serde_json::from_str::<serde_json::Value>(json).unwrap();
        let cues = parse_asr(json).unwrap();
        assert!(cues.windows(2).all(|c| c[0].end_ms <= c[1].start_ms));
        assert_eq!(
            cues.iter().map(|c| c.text.as_str()).collect::<String>(),
            expected["transcription"][0]["text"].as_str().unwrap()
        );
    }
}

#[test]
fn silence_is_not_a_subtitle() {
    let result = parse_asr(include_str!("fixtures/silence.json"));
    assert!(result.is_err() || result.unwrap().is_empty());
}
