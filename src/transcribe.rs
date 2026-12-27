//! Transcription: Apple's SpeechAnalyzer through `scrawl-helper` (measured word and segment
//! timings), Hex when `"transcriber": "hex"` is set and Hex is connected (`crate::hex`; word
//! times estimated), or a program of the user's when `"transcriber": "command"`
//! (`crate::command_transcriber`). Any Hex or command trouble falls back to Apple for that
//! recording.

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::Result;

use crate::audio::RecordedAudio;
use crate::model::TranscriptData;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Engine {
    #[default]
    Apple,
    Hex,
    Command,
}

impl Engine {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "apple" => Some(Self::Apple),
            "hex" => Some(Self::Hex),
            "command" => Some(Self::Command),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Hex => "hex",
            Self::Command => "command",
        }
    }

    /// The configured engine: `"transcriber"` in the config file, Apple when missing or unknown.
    pub fn configured() -> Self {
        crate::handoff::transcriber()
            .as_deref()
            .and_then(Self::parse)
            .unwrap_or_default()
    }

    /// What recordings use now: a command-line `--transcriber`, else the configured engine.
    pub fn preferred() -> Self {
        match OVERRIDE.load(Ordering::Relaxed) {
            1 => Self::Apple,
            2 => Self::Hex,
            3 => Self::Command,
            _ => Self::configured(),
        }
    }
}

/// The on-device engine's name in menus: Apple's SpeechAnalyzer on macOS; on Windows, Parakeet
/// through `transcribe.cpp` (`crate::win::speech`). Both are `Engine::Apple` in the config.
#[cfg(target_os = "macos")]
pub const LOCAL_ENGINE_TITLE: &str = "Apple Speech";
#[cfg(not(target_os = "macos"))]
pub const LOCAL_ENGINE_TITLE: &str = "Parakeet (on this PC)";

static OVERRIDE: AtomicU8 = AtomicU8::new(0);
static LOGGED_NOT_CONNECTED: std::sync::Once = std::sync::Once::new();
static LOGGED_NO_COMMAND: std::sync::Once = std::sync::Once::new();

/// What the Settings window's Transcription controls show. A Hex preference stays saved while Hex
/// is away, but the active choice follows what recordings would really use.
#[derive(Debug, PartialEq, Eq)]
pub struct MenuState {
    pub hex_title: &'static str,
    pub hex_enabled: bool,
    pub hex_checked: bool,
    /// Ready Hex models as `(id, title, chosen)`, empty when Hex is away.
    pub models: Vec<(String, String, bool)>,
}

pub fn menu_state(
    preferred: Engine,
    status: Option<&crate::hex::Status>,
    configured_model: Option<&str>,
) -> MenuState {
    let Some(status) = status else {
        return MenuState {
            hex_title: "Hex (not running)",
            hex_enabled: false,
            hex_checked: false,
            models: Vec::new(),
        };
    };
    let chosen = crate::hex::pick_model(&status.models, configured_model);
    let models: Vec<_> = status
        .usable_models()
        .map(|model| {
            let title = if model.name.is_empty() {
                &model.id
            } else {
                &model.name
            };
            (
                model.id.clone(),
                title.clone(),
                chosen.as_deref() == Some(model.id.as_str()),
            )
        })
        .collect();
    let ready = chosen.is_some();
    MenuState {
        hex_title: if ready { "Hex" } else { "Hex (no model ready)" },
        hex_enabled: ready,
        hex_checked: ready && preferred == Engine::Hex,
        models,
    }
}

/// Pins the engine for this process (`scrawl reprocess --transcriber`).
pub fn set_override(engine: Engine) {
    OVERRIDE.store(
        match engine {
            Engine::Apple => 1,
            Engine::Hex => 2,
            Engine::Command => 3,
        },
        Ordering::Relaxed,
    );
}

/// Missing microphones and a failed transcriber never prevent saving a bundle.
pub fn transcribe(wav: Option<&Path>, audio: Option<&RecordedAudio>) -> TranscriptData {
    let (Some(wav), Some(audio)) = (wav, audio.filter(|audio| audio.sample_count > 0)) else {
        return TranscriptData {
            source: "none".into(),
            ..Default::default()
        };
    };
    let live = audio.live.take();
    let engine = Engine::preferred();
    let mut transcript = run(
        engine,
        || match engine {
            Engine::Apple => Ok(None),
            Engine::Hex => try_hex(audio),
            Engine::Command => try_command(wav, audio),
        },
        || {
            live.and_then(|live| finish_live(live, audio))
                .unwrap_or_else(|| apple(wav))
        },
    );
    let replacements = crate::handoff::transcript_replacements();
    fix_names(&mut transcript, &replacements);
    transcript
}

/// Applies user-configured whole-word, case-insensitive replacements (`transcriptReplacements`
/// in `~/.config/scrawl/config.json`) to the transcript text, segments, and word timings so the
/// summary, `scrawl.json`, and phrase lookups (`zoom --at`) all agree.
pub(crate) fn fix_names(transcript: &mut TranscriptData, replacements: &[(String, String)]) {
    if replacements.is_empty() {
        return;
    }
    transcript.text = fix_names_in(&transcript.text, replacements);
    for segment in &mut transcript.segments {
        segment.text = fix_names_in(&segment.text, replacements);
    }
    merge_split_words(&mut transcript.words, replacements);
    for word in &mut transcript.words {
        word.text = fix_names_in(&word.text, replacements);
    }
}

/// Multi-word replacements (such as `"A & B"` -> `"ANB"` or `"foo bar"` -> `"FooBar"`) can be
/// split across adjacent word timings by the speech engine. Merges any span of consecutive words
/// that forms a whole-word match reaching both ends, keeping outer punctuation and the full
/// `(t0, t1)` time range.
fn merge_split_words(
    words: &mut Vec<crate::model::WordTiming>,
    replacements: &[(String, String)],
) {
    let multi: Vec<(&str, &str, usize)> = replacements
        .iter()
        .filter_map(|(heard, meant)| {
            let count = heard.split_whitespace().count();
            (count >= 2).then_some((heard.as_str(), meant.as_str(), count))
        })
        .collect();
    if multi.is_empty() {
        return;
    }
    let max_span = multi.iter().map(|(_, _, count)| *count).max().unwrap_or(0);

    let mut i = 0;
    while i + 1 < words.len() {
        let limit = max_span.min(words.len() - i);
        for span in (2..=limit).rev() {
            if words[i].text.trim().is_empty() || words[i + span - 1].text.trim().is_empty() {
                continue;
            }
            let (phrase, first_end, last_start) = join_word_span(&words[i..i + span]);
            if let Some(fixed) = replace_spanning(&phrase, first_end, last_start, &multi) {
                words[i].text = fixed;
                words[i].t1 = words[i].t1.max(words[i + span - 1].t1);
                words.drain(i + 1..i + span);
                break;
            }
        }
        i += 1;
    }
}

fn join_word_span(slice: &[crate::model::WordTiming]) -> (String, usize, usize) {
    let mut phrase = String::new();
    let mut first_end = 0;
    let mut last_start = 0;
    let last_idx = slice.len() - 1;
    for (idx, word) in slice.iter().enumerate() {
        if idx > 0 {
            phrase.push(' ');
        }
        let part = if idx == 0 {
            word.text.trim_end()
        } else if idx == last_idx {
            word.text.trim_start()
        } else {
            word.text.trim()
        };
        if idx == last_idx {
            last_start = phrase.len();
        }
        phrase.push_str(part);
        if idx == 0 {
            first_end = phrase.len();
        }
    }
    (phrase, first_end, last_start)
}

fn replace_spanning(
    phrase: &str,
    first_end: usize,
    last_start: usize,
    multi: &[(&str, &str, usize)],
) -> Option<String> {
    let lower = phrase.to_ascii_lowercase();
    for &(heard, meant, _) in multi {
        let needle = heard.to_ascii_lowercase();
        for (at, _) in lower.match_indices(&needle) {
            let end = at + needle.len();
            if at >= first_end || end <= last_start {
                continue;
            }
            let before_ok = phrase[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
            let after_ok = phrase[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric());
            if !before_ok || !after_ok {
                continue;
            }
            let fixed = format!("{}{}{}", &phrase[..at], meant, &phrase[end..]);
            if fixed != phrase {
                return Some(fixed);
            }
        }
    }
    None
}

fn fix_names_in(text: &str, replacements: &[(String, String)]) -> String {
    let mut out = text.to_string();
    for (heard, meant) in replacements {
        if heard.is_empty() {
            continue;
        }
        let lower = out.to_ascii_lowercase();
        let needle = heard.to_ascii_lowercase();
        let mut fixed = String::with_capacity(out.len());
        let mut last = 0;
        for (at, _) in lower.match_indices(&needle) {
            let end = at + needle.len();
            let before_ok = out[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
            let after_ok = out[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric());
            if at < last || !before_ok || !after_ok {
                continue;
            }
            fixed.push_str(&out[last..at]);
            fixed.push_str(meant);
            last = end;
        }
        fixed.push_str(&out[last..]);
        out = fixed;
    }
    out
}

/// The transcript made while recording, or `None` (logged) to transcribe the WAV instead.
fn finish_live(
    live: crate::live_transcribe::Live,
    audio: &RecordedAudio,
) -> Option<TranscriptData> {
    match live.finish(&audio.wav_bytes) {
        Ok(done) => {
            crate::capture::scrawl_log(format!(
                "Live transcription: {} words, {} of {} ms streamed, tail {} ms",
                done.transcript.words.len(),
                done.streamed_samples as u64 * 1_000 / 16_000,
                audio.duration_ms,
                done.tail_ms
            ));
            Some(done.transcript)
        }
        Err(error) => {
            crate::capture::scrawl_log(format!(
                "Live transcription failed, transcribing the recording: {error:#}"
            ));
            None
        }
    }
}

/// The preferred engine when it isn't Apple, with Apple as the answer to anything it can't do.
/// `other` returns `Ok(None)` when that engine isn't there at all (Hex not connected or without a
/// ready model, no usable `transcribeCommand`).
fn run(
    engine: Engine,
    other: impl FnOnce() -> Result<Option<TranscriptData>>,
    apple: impl FnOnce() -> TranscriptData,
) -> TranscriptData {
    let name = match engine {
        Engine::Apple => return apple(),
        Engine::Hex => "Hex",
        Engine::Command => "Command",
    };
    match other() {
        Ok(Some(transcript)) => return transcript,
        Ok(None) => {}
        Err(error) => crate::capture::scrawl_log(format!(
            "{name} transcription failed, using {LOCAL_ENGINE_TITLE}: {error:#}"
        )),
    }
    apple()
}

/// Runs `transcribeCommand`. Its errors are fixed reasons (`command_transcriber::Failure`),
/// never what the program printed or was given.
fn try_command(wav: &Path, audio: &RecordedAudio) -> Result<Option<TranscriptData>> {
    let program = match crate::handoff::transcribe_command() {
        Ok(program) => program,
        Err(unusable) => {
            LOGGED_NO_COMMAND.call_once(|| {
                crate::capture::scrawl_log(format!(
                    "Command transcriber preferred but {unusable}; using {LOCAL_ENGINE_TITLE}"
                ));
            });
            return Ok(None);
        }
    };
    let transcript =
        crate::command_transcriber::transcribe(&program, wav, audio.sample_count, &mut |line| {
            crate::capture::scrawl_log(line)
        })?;
    Ok(Some(transcript))
}

fn try_hex(audio: &RecordedAudio) -> Result<Option<TranscriptData>> {
    let not_connected = |reason: String| {
        LOGGED_NOT_CONNECTED.call_once(|| {
            crate::capture::scrawl_log(format!(
                "Hex preferred but unavailable ({reason}); using {LOCAL_ENGINE_TITLE}"
            ));
        });
        Ok(None)
    };
    let client = match crate::hex::Client::connect() {
        Ok(client) => client,
        Err(error) => return not_connected(format!("{error:#}")),
    };
    let models = client.models()?;
    let configured = crate::handoff::hex_model();
    let Some(model) = crate::hex::pick_model(&models, configured.as_deref()) else {
        return not_connected("no ready model".into());
    };
    crate::hex::transcribe_audio(&client, &model, &crate::handoff::hex_language(), audio).map(Some)
}

fn apple(wav: &Path) -> TranscriptData {
    let transcript = crate::helper::transcribe(wav).unwrap_or_else(|error| {
        crate::capture::scrawl_log(format!("{LOCAL_ENGINE_TITLE} failed: {error:#}"));
        TranscriptData {
            source: "offline".into(),
            missing: Some(crate::model::MissingTranscript {
                reason: format!("{LOCAL_ENGINE_TITLE} failed ({error:#})."),
                retry: false,
            }),
            ..Default::default()
        }
    });
    if let Some(missing) = &transcript.missing {
        crate::capture::scrawl_log(format!("No transcript: {}", missing.reason));
        if missing.retry {
            crate::speech_model::ensure();
        }
    }
    transcript
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(source: &str) -> TranscriptData {
        TranscriptData {
            source: source.into(),
            ..Default::default()
        }
    }

    #[test]
    fn configured_transcript_replacements_apply_everywhere() {
        let replacements = vec![
            ("A & B".to_owned(), "ANB".to_owned()),
            ("A&B".to_owned(), "ANB".to_owned()),
            ("".to_owned(), "ignored".to_owned()),
        ];
        assert_eq!(
            fix_names_in("So the A&B app. To open A&B. a&b and A & B", &replacements),
            "So the ANB app. To open ANB. ANB and ANB"
        );
        assert_eq!(fix_names_in("AA&BX stays", &replacements), "AA&BX stays");
        assert_eq!(fix_names_in("the A&B app", &[]), "the A&B app");
        let mut transcript = TranscriptData {
            text: "the A&B app".into(),
            segments: vec![crate::model::TranscriptSegment {
                t0: 0,
                t1: 1,
                text: "the A&B app".into(),
            }],
            words: vec![crate::model::WordTiming {
                t0: 0,
                t1: 1,
                text: "A&B.".into(),
            }],
            ..Default::default()
        };
        fix_names(&mut transcript, &replacements);
        assert_eq!(transcript.text, "the ANB app");
        assert_eq!(transcript.segments[0].text, "the ANB app");
        assert_eq!(transcript.words[0].text, "ANB.");
    }

    #[test]
    fn split_word_replacements_keep_full_time_and_punctuation() {
        let replacements = vec![
            ("A & B".to_owned(), "ANB".to_owned()),
            ("A&B".to_owned(), "ANB".to_owned()),
            ("foo bar".to_owned(), "FooBar".to_owned()),
        ];
        let make_words = |items: &[&str]| -> Vec<crate::model::WordTiming> {
            items
                .iter()
                .enumerate()
                .map(|(t, text)| crate::model::WordTiming {
                    t0: t as u64,
                    t1: t as u64 + 1,
                    text: (*text).into(),
                })
                .collect()
        };

        // Three-part split with punctuation plus a non-matching neighbor.
        let mut transcript = named("apple");
        transcript.words = make_words(&["a", "&", "B,", "AA", "&", "B"]);
        fix_names(&mut transcript, &replacements);
        assert_eq!(transcript.words.len(), 4);
        assert_eq!(transcript.words[0].text, "ANB,");
        assert_eq!((transcript.words[0].t0, transcript.words[0].t1), (0, 3));
        assert_eq!(transcript.words[1].text, "AA");

        // Two-word phrase split across timings, plus outer punctuation and partial splits.
        let mut multi = named("apple");
        multi.words = make_words(&["open", "(foo", "bar).", "a &", "B,", "A&B", "now"]);
        fix_names(&mut multi, &replacements);
        let texts: Vec<&str> = multi.words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, vec!["open", "(FooBar).", "ANB,", "ANB", "now"]);
        assert_eq!((multi.words[1].t0, multi.words[1].t1), (1, 3));
        assert_eq!((multi.words[2].t0, multi.words[2].t1), (3, 5));
        assert_eq!((multi.words[3].t0, multi.words[3].t1), (5, 6));
    }

    #[test]
    fn engine_names_parse_and_unknown_is_not_an_engine() {
        assert_eq!(Engine::parse("hex"), Some(Engine::Hex));
        assert_eq!(Engine::parse(" Apple "), Some(Engine::Apple));
        assert_eq!(Engine::parse("Command"), Some(Engine::Command));
        assert_eq!(Engine::parse("whisper"), None);
        assert_eq!(Engine::default(), Engine::Apple);
    }

    #[test]
    fn apple_preference_never_asks_another_engine() {
        let result = run(
            Engine::Apple,
            || panic!("no other engine may be asked"),
            || named("speech-analyzer"),
        );
        assert_eq!(result.source, "speech-analyzer");
    }

    #[test]
    fn the_preferred_engine_is_used_when_it_answers() {
        for (engine, source) in [
            (Engine::Hex, "hex:parakeet_v3"),
            (Engine::Command, "command:whisper-scrawl"),
        ] {
            let result = run(
                engine,
                || Ok(Some(named(source))),
                || panic!("Apple must not be asked"),
            );
            assert_eq!(result.source, source);
        }
    }

    #[test]
    fn an_unavailable_or_failing_engine_falls_back_to_apple() {
        for engine in [Engine::Hex, Engine::Command] {
            let apple = || named("speech-analyzer");
            assert_eq!(run(engine, || Ok(None), apple).source, "speech-analyzer");
            let failed = run(engine, || Err(anyhow::anyhow!("took too long")), apple);
            assert_eq!(failed.source, "speech-analyzer");
        }
    }

    #[test]
    fn menu_follows_what_recordings_would_use() {
        use crate::hex::{Model, Status};
        let status = |models: Vec<Model>| Status {
            version: "2.2.0".into(),
            models,
        };
        let ready = |id: &str, name: &str| Model {
            id: id.into(),
            name: name.into(),
            installed: true,
            verified: true,
        };

        let away = menu_state(Engine::Hex, None, None);
        assert!(!away.hex_checked && !away.hex_enabled);
        assert_eq!(away.hex_title, "Hex (not running)");

        let up = status(vec![
            ready("parakeet_v3", "Parakeet v3"),
            ready("qwen3_asr06_b", ""),
        ]);
        let hex = menu_state(Engine::Hex, Some(&up), Some("qwen3_asr06_b"));
        assert!(hex.hex_checked && hex.hex_enabled);
        assert_eq!(
            hex.models,
            vec![
                ("parakeet_v3".into(), "Parakeet v3".into(), false),
                ("qwen3_asr06_b".into(), "qwen3_asr06_b".into(), true),
            ]
        );
        let apple = menu_state(Engine::Apple, Some(&up), None);
        assert!(!apple.hex_checked && apple.hex_enabled);

        let empty = status(vec![Model {
            id: "parakeet_v3".into(),
            name: String::new(),
            installed: false,
            verified: false,
        }]);
        let none = menu_state(Engine::Hex, Some(&empty), None);
        assert!(!none.hex_checked && !none.hex_enabled && none.models.is_empty());
        assert_eq!(none.hex_title, "Hex (no model ready)");
    }

    #[test]
    fn no_audio_is_none_without_asking_any_engine() {
        assert_eq!(transcribe(None, None).source, "none");
    }
}
