//! 로컬 Cohere Transcribe 2(transcribe.cpp, Mac에서는 Metal 가속)로 음성 파일을 텍스트로 바꾼다.

use std::ops::Range;
use std::path::Path;

use anyhow::{bail, Context, Result};
use transcribe_cpp::{Error as EngineError, Model, RunOptions, TimestampKind, Transcript as EngineTranscript};

use crate::audio;

/// 한 번에 엔진에 넘기는 오디오 길이(초). 엔진은 안에서 다시 30초 남짓으로 나눠 받아쓰지만
/// 진행률을 알려 주지 않으므로, 이 단위로 잘라 넘기면서 진행률을 계산한다.
const BLOCK_SEC: usize = 180;
/// 블록 끝 앞쪽 이 구간에서 가장 조용한 곳을 골라 자른다(말 중간에서 끊기지 않도록).
const CUT_SEARCH_SEC: usize = 10;
/// 조용한 곳을 찾을 때 쓰는 창 길이(밀리초).
const ENERGY_WINDOW_MS: usize = 100;

/// 한 번 올려 둔 Cohere Transcribe 모델. 받아쓰기마다 새 세션을 만들어 쓴다.
pub struct Transcriber {
    model: Model,
    language: String,
}

/// 받아쓰기 결과.
pub struct Transcript {
    /// `[mm:ss] 문장` 형식의 줄 목록.
    pub text: String,
    pub duration_sec: f64,
}

impl Transcriber {
    pub fn load(model_path: &Path, language: &str) -> Result<Transcriber> {
        if !model_path.exists() {
            bail!("받아쓰기 모델 파일이 없습니다: {}", model_path.display());
        }
        let model = Model::load(model_path).context("받아쓰기 모델을 불러오지 못했습니다")?;
        let caps = model.capabilities().context("받아쓰기 모델 정보를 읽지 못했습니다")?;
        if !caps.languages.is_empty() && !caps.languages.iter().any(|l| l == language) {
            bail!(
                "이 모델은 '{language}' 언어를 받아쓰지 못합니다 (지원 언어: {})",
                caps.languages.join(", ")
            );
        }
        tracing::info!("받아쓰기 엔진: {} ({})", model.arch(), model.backend());
        Ok(Transcriber { model, language: language.to_string() })
    }

    /// 오디오 파일을 받아쓴다. 블로킹 함수이므로 `spawn_blocking` 안에서 부른다.
    /// `on_progress`는 0~100 사이 진행률로 불린다.
    ///
    /// Cohere Transcribe 2는 이름 같은 단어 힌트(프롬프트)를 받지 않는다.
    /// 참석자 이름 표기는 요약 단계에서 바로잡는다.
    pub fn transcribe(&self, audio_path: &Path, mut on_progress: impl FnMut(i32)) -> Result<Transcript> {
        let samples = audio::decode_to_16k_mono(audio_path)?;
        let duration_sec = samples.len() as f64 / audio::SAMPLE_RATE as f64;

        let mut session = self.model.session().context("받아쓰기 세션을 만들지 못했습니다")?;
        let options = RunOptions {
            language: Some(self.language.clone()),
            timestamps: TimestampKind::Word,
            ..Default::default()
        };

        on_progress(0);
        let mut lines = Vec::new();
        for block in split_blocks(&samples, audio::SAMPLE_RATE as usize) {
            let offset_ms = (block.start as u64 * 1000 / audio::SAMPLE_RATE as u64) as i64;
            let result = match session.run(&samples[block.clone()], &options) {
                Ok(r) => r,
                // 디코딩이 반복되거나 길이 한도에 걸리면 그때까지 받아쓴 부분을 살려 쓴다.
                Err(EngineError::OutputRepetition { partial: Some(p), .. })
                | Err(EngineError::OutputTruncated { partial: Some(p), .. }) => {
                    tracing::warn!("받아쓰기 일부가 잘렸습니다 ({}초 부근)", offset_ms / 1000);
                    *p
                }
                Err(e) => return Err(anyhow::Error::new(e).context("받아쓰기에 실패했습니다")),
            };
            lines.extend(to_lines(&result, offset_ms));
            on_progress((block.end * 100 / samples.len().max(1)) as i32);
        }
        Ok(Transcript { text: lines.join("\n"), duration_sec })
    }
}

/// 긴 오디오를 `BLOCK_SEC` 안팎의 블록으로 나눈다. 블록 경계는 끝 앞쪽에서 가장 조용한 곳.
fn split_blocks(samples: &[f32], rate: usize) -> Vec<Range<usize>> {
    let block = BLOCK_SEC * rate;
    let search = CUT_SEARCH_SEC * rate;
    let window = (ENERGY_WINDOW_MS * rate / 1000).max(1);

    let mut blocks = Vec::new();
    let mut start = 0;
    // 남은 길이가 블록 + 탐색 구간보다 길 때만 자른다. 그래야 마지막 블록이 탐색 구간보다
    // 짧아지지 않는다(블록은 최대 BLOCK_SEC + CUT_SEARCH_SEC 초).
    while samples.len() - start > block + search {
        let end = start + block;
        // [end - search, end) 구간을 창 단위로 훑어 에너지가 가장 작은 창의 가운데에서 자른다.
        let mut best = (f32::MAX, end);
        let mut w = end - search;
        while w + window <= end {
            let energy: f32 = samples[w..w + window].iter().map(|s| s * s).sum();
            if energy < best.0 {
                best = (energy, w + window / 2);
            }
            w += window;
        }
        blocks.push(start..best.1);
        start = best.1;
    }
    if start < samples.len() {
        blocks.push(start..samples.len());
    }
    blocks
}

/// 엔진 결과를 `[mm:ss] 문장` 줄로 바꾼다. 단어 타임스탬프로 문장마다 줄을 나누고,
/// 단어 정렬에 실패한 조각은 조각 단위 줄로 대신한다.
fn to_lines(result: &EngineTranscript, offset_ms: i64) -> Vec<String> {
    let mut lines = Vec::new();
    for (index, segment) in result.segments.iter().enumerate() {
        let words: Vec<_> = result.words.iter().filter(|w| w.seg_index as usize == index).collect();
        if words.is_empty() {
            push_line(&mut lines, offset_ms + segment.t0_ms, &segment.text);
            continue;
        }
        let mut sentence = String::new();
        let mut sentence_start = 0;
        for word in words {
            let text = word.text.trim();
            if text.is_empty() {
                continue;
            }
            if sentence.is_empty() {
                sentence_start = word.t0_ms;
            } else {
                sentence.push(' ');
            }
            sentence.push_str(text);
            if ends_sentence(text) {
                push_line(&mut lines, offset_ms + sentence_start, &sentence);
                sentence.clear();
            }
        }
        push_line(&mut lines, offset_ms + sentence_start, &sentence);
    }
    lines
}

fn ends_sentence(word: &str) -> bool {
    word.ends_with(['.', '?', '!', '。', '？', '！'])
}

fn push_line(lines: &mut Vec<String>, start_ms: i64, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let sec = start_ms.max(0) / 1000;
    lines.push(format!("[{:02}:{:02}] {}", sec / 60, sec % 60, text));
}

#[cfg(test)]
mod tests {
    use super::*;
    use transcribe_cpp::{Segment, Word};

    /// 실제 모델로 끝까지 받아써 본다. 모델과 음성 파일이 있어야 하므로 직접 실행한다.
    /// `NOKO_TEST_MODEL=models/x.gguf NOKO_TEST_AUDIO=a.wav cargo test --release -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn transcribe_real_file() {
        let model = std::env::var("NOKO_TEST_MODEL").expect("NOKO_TEST_MODEL");
        let audio = std::env::var("NOKO_TEST_AUDIO").expect("NOKO_TEST_AUDIO");
        let t = Transcriber::load(Path::new(&model), "ko").unwrap();
        let mut progress = Vec::new();
        let started = std::time::Instant::now();
        let out = t.transcribe(Path::new(&audio), |p| progress.push(p)).unwrap();
        println!("{}\n---\n{:.0}초 분량, {:.1}초 걸림, 진행률 {progress:?}", out.text, out.duration_sec, started.elapsed().as_secs_f64());
        assert!(!out.text.is_empty());
        assert_eq!(progress.last(), Some(&100));
    }

    #[test]
    fn short_audio_is_one_block() {
        let samples = vec![0.1; 16_000 * 60];
        assert_eq!(split_blocks(&samples, 16_000), vec![0..samples.len()]);
    }

    #[test]
    fn tail_never_becomes_a_tiny_block() {
        let rate = 16_000;
        for len in [BLOCK_SEC * rate + 1, (BLOCK_SEC + CUT_SEARCH_SEC + 1) * rate] {
            let mut samples = vec![0.5; len];
            // 가장 조용한 곳을 블록 끝 바로 앞에 둬서 꼬리가 짧아지기 쉬운 상황을 만든다.
            samples[BLOCK_SEC * rate - rate / 10..BLOCK_SEC * rate].fill(0.0);
            let blocks = split_blocks(&samples, rate);
            assert_eq!(blocks.last().unwrap().end, len);
            for b in &blocks {
                assert!(b.len() >= CUT_SEARCH_SEC * rate, "len {len}: {blocks:?}");
            }
        }
    }

    #[test]
    fn long_audio_is_cut_at_the_quietest_point() {
        let rate = 16_000;
        let mut samples = vec![0.5; rate * (BLOCK_SEC + 30)];
        // 블록 끝 3초 앞에 조용한 구간을 둔다.
        let quiet = (BLOCK_SEC - 3) * rate;
        samples[quiet..quiet + rate / 2].fill(0.0);
        let blocks = split_blocks(&samples, rate);
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].end >= quiet && blocks[0].end <= quiet + rate / 2, "{blocks:?}");
        assert_eq!(blocks[1], blocks[0].end..samples.len());
    }

    fn word(text: &str, t0_ms: i64) -> Word {
        Word { text: text.into(), t0_ms, t1_ms: t0_ms + 300, ..Default::default() }
    }

    #[test]
    fn words_become_sentence_lines_with_offset() {
        let result = EngineTranscript {
            segments: vec![Segment { text: "안녕하세요. 회의를 시작하겠습니다".into(), ..Default::default() }],
            words: vec![word("안녕하세요.", 1_000), word("회의를", 2_500), word("시작하겠습니다", 3_000)],
            ..Default::default()
        };
        assert_eq!(
            to_lines(&result, 60_000),
            vec!["[01:01] 안녕하세요.", "[01:02] 회의를 시작하겠습니다"]
        );
    }

    #[test]
    fn segment_without_words_falls_back_to_segment_text() {
        let result = EngineTranscript {
            segments: vec![Segment { text: " 정렬 실패 조각 ".into(), t0_ms: 30_000, ..Default::default() }],
            ..Default::default()
        };
        assert_eq!(to_lines(&result, 0), vec!["[00:30] 정렬 실패 조각"]);
    }
}
