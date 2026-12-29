//! Greedy decoding with one incremental text cache per audio window.
//! Only private scratch contains token IDs, attention maps and transcribed text.
use super::{
    encoder::{by_head, STEPS},
    math::{add, dot, gemv, softmax, HEAD},
    model::{Attention, Model},
};
use anyhow::{ensure, Context, Result};
use whisper_apr::tokenizer::special_tokens::{
    language_token, EOT, NO_SPEECH, TIMESTAMP_BASE, TRANSCRIBE,
};

const END: usize = EOT as usize;
const TIMES: usize = TIMESTAMP_BASE as usize;
pub(super) const CONTEXT: usize = 448;
const FRAME: usize = 320; // 20 ms of 16 kHz audio per timestamp

pub(super) struct Cue {
    /// Sample indices relative to the start of this window.
    pub start: usize,
    pub end: usize,
    pub text: String,
}

struct Cache {
    keys: Vec<f32>,
    values: Vec<f32>,
    audio_keys: Vec<f32>,
    audio_values: Vec<f32>,
}

pub(super) struct Decoder<'a> {
    model: &'a Model,
    cache: Vec<Cache>,
    position: usize,
}

impl Model {
    fn decoder(&self, encoded: &[f32]) -> Decoder<'_> {
        let cache = self
            .decoder
            .iter()
            .map(|(_, cross)| Cache {
                keys: Vec::new(),
                values: Vec::new(),
                audio_keys: by_head(&cross.key.project(encoded, STEPS), STEPS),
                audio_values: by_head(&cross.value.project(encoded, STEPS), STEPS),
            })
            .collect();
        Decoder {
            model: self,
            cache,
            position: 0,
        }
    }
}

// The host keeps ownership of the checkpoint. An automatic Metal failure
// discards the device and retries only the current, unpublished window.
pub(super) struct Engine {
    model: Model,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    metal: Option<super::gpu::Gpu>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    required: bool,
}

impl Engine {
    pub fn new(model: Model, backend: &str) -> Result<Self> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let required = backend == "metal";
            let metal = match backend {
                "cpu" => None,
                "metal" => {
                    let device = super::gpu::Gpu::new(&model)?;
                    // The developer comparison requires this exact confirmation.
                    eprintln!("monarr-speech-backend=metal");
                    Some(device)
                }
                _ => super::gpu::Gpu::new(&model).ok(),
            };
            let mut model = model;
            if required {
                // A forced Metal job never retries on the CPU.
                model.discard_backup();
            } else if metal.is_none() {
                model.prepare_cpu()?;
            }
            Ok(Self {
                model,
                metal,
                required,
            })
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            ensure!(backend != "metal", "Metal speech requires Apple Silicon");
            Ok(Self { model })
        }
    }

    pub fn window<T>(&mut self, audio: &[f32], run: impl Fn(Window<'_>) -> Result<T>) -> Result<T> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(gpu) = &self.metal {
            let model = &self.model;
            let input = model.features(audio)?;
            let mut scores = vec![0.; model.embedding_rows()];
            let prediction = gpu
                .start(&input, model.start_token, &mut scores)
                .and_then(|()| run(Window::Metal { gpu, model, scores }));
            if prediction.is_ok() || self.required {
                return prediction;
            }
            self.metal = None;
            self.model.prepare_cpu()?;
        }
        let model = &self.model;
        let mut decoder = model.decoder(&model.encode(audio)?);
        let first = decoder.start();
        run(Window::Cpu { decoder, first })
    }

    pub fn transcribe(&mut self, audio: &[f32], language: &str) -> Result<Vec<Cue>> {
        if audio.iter().all(|&x| x == 0.) {
            return Ok(Vec::new());
        }
        self.window(audio, |window| window.transcribe(audio.len(), language))
    }
}

// A language vote and any subsequent transcription share the same audio
// features, projected keys and values, and first decoder step.
pub(super) enum Window<'a> {
    Cpu {
        decoder: Decoder<'a>,
        first: Vec<f32>,
    },
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Metal {
        gpu: &'a super::gpu::Gpu,
        model: &'a Model,
        scores: Vec<f32>,
    },
}

impl Window<'_> {
    pub fn detect(&self) -> Result<(String, f32)> {
        match self {
            Self::Cpu { decoder, first } => decoder.detect(first),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Metal { scores, .. } => super::language_vote(scores),
        }
    }
    pub fn transcribe(self, samples: usize, language: &str) -> Result<Vec<Cue>> {
        let lang = language_token(language).context("unsupported speech language")?;
        match self {
            Self::Cpu { mut decoder, first } => decoder.transcribe(&first, samples, lang),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Metal { gpu, model, scores } => {
                let mut batch = super::gpu::Batch::default();
                generate(model, samples, scores, |position, token, _, scores| {
                    if position == 2 {
                        gpu.prompt(lang, TRANSCRIBE, scores)
                    } else {
                        gpu.step(&mut batch, position as u32, token as u32, scores)
                    }
                })
            }
        }
    }
}

impl Attention {
    fn attend(&self, x: &mut [f32], keys: &[f32], values: &[f32], cross: bool) {
        let query = self.query.project(x, 1);
        let width = x.len();
        let steps = keys.len() / width;
        let mut scores = [0.; STEPS];
        let scores = &mut scores[..steps];
        // Audio is fixed for the entire decode, so its K/V are head-major.
        // Text is appended one row at a time and stays in token order.
        let stride = if cross { HEAD } else { width };
        for (h, (q, out)) in query
            .as_chunks::<HEAD>()
            .0
            .iter()
            .zip(x.as_chunks_mut::<HEAD>().0.iter_mut())
            .enumerate()
        {
            let from = if cross { h * steps * HEAD } else { h * HEAD };
            #[cfg(target_os = "macos")]
            if cross {
                let range = from..from + steps * HEAD;
                gemv(q, &keys[range.clone()], scores);
                softmax(scores);
                super::matrix::matvec(scores, &values[range], out, true);
                continue;
            }
            for (s, key) in scores.iter_mut().zip(keys[from..].chunks(stride)) {
                *s = dot(q, &key[..HEAD]);
            }
            softmax(scores);
            out.fill(0.);
            for (&p, val) in scores.iter().zip(values[from..].chunks(stride)) {
                for (o, &v) in out.iter_mut().zip(&val[..HEAD]) {
                    *o += p * v;
                }
            }
        }
    }
}

impl Decoder<'_> {
    fn step(&mut self, token: usize) -> Vec<f32> {
        let width = self.model.width;
        let offset = self.position * width;
        let mut x = self.model.embedding[token * width..(token + 1) * width].to_vec();
        add(&mut x, &self.model.text_positions[offset..offset + width]);
        for ((block, cross), cache) in self.model.decoder.iter().zip(&mut self.cache) {
            let attn = &block.attention;
            let mut norm = attn.norm.apply(&x);
            cache.keys.extend_from_slice(&attn.key.project(&norm, 1));
            cache
                .values
                .extend_from_slice(&attn.value.project(&norm, 1));
            attn.attend(&mut norm, &cache.keys, &cache.values, false);
            add(&mut x, &attn.output.project(&norm, 1));
            let mut norm = cross.norm.apply(&x);
            cross.attend(&mut norm, &cache.audio_keys, &cache.audio_values, true);
            add(&mut x, &cross.output.project(&norm, 1));
            block.feed_forward(&mut x, 1);
        }
        self.position += 1;
        self.model.output.apply(&x)
    }

    fn start(&mut self) -> Vec<f32> {
        self.step(self.model.start_token as usize)
    }

    pub fn detect(&self, first: &[f32]) -> Result<(String, f32)> {
        let width = self.model.width;
        let embeddings = &self.model.embedding;
        let mut logits = vec![0.; embeddings.len() / width];
        // The language vote normalizes over language tokens alone. Do not
        // compute a projection for every word in the vocabulary.
        let rows = super::language_rows(logits.len())?;
        gemv(
            first,
            &embeddings[rows.start * width..rows.end * width],
            &mut logits[rows],
        );
        if logits.len() == 51866 {
            logits[51865] = dot(first, &embeddings[51865 * width..]);
        }
        super::language_vote(&logits)
    }

    fn transcribe(&mut self, first: &[f32], samples: usize, language: u32) -> Result<Vec<Cue>> {
        let weights = &self.model.embedding;
        let mut scores = vec![0.; weights.len() / self.model.width];
        gemv(first, weights, &mut scores);
        self.step(language as usize);
        generate(self.model, samples, scores, |_, token, next, scores| {
            let hidden = self.step(token);
            if next == Next::Start {
                let n = self.model.width;
                gemv(
                    &hidden,
                    &weights[TIMES * n..(TIMES + 51) * n],
                    &mut scores[TIMES..TIMES + 51],
                );
            } else if next == Next::Boundary {
                // A closing timestamp may be followed only by EOT or the
                // opening timestamp of the next phrase.
                let n = self.model.width;
                scores[END] = dot(&hidden, &weights[END * n..(END + 1) * n]);
                gemv(&hidden, &weights[TIMES * n..], &mut scores[TIMES..]);
            } else {
                gemv(&hidden, weights, scores);
            }
            Ok(())
        })
    }
}

// The two backends share exactly the same timestamp, silence and
// repetition policies. The first two positions are start-of-text and language.
fn generate(
    model: &Model,
    samples: usize,
    mut scores: Vec<f32>,
    mut predict: impl FnMut(usize, usize, Next, &mut [f32]) -> Result<()>,
) -> Result<Vec<Cue>> {
    ensure!(model.vocab.len() == END, "missing speech vocabulary");
    let frames = samples.div_ceil(FRAME);
    ensure!((1..=STEPS).contains(&frames), "invalid speech window");
    let quiet = no_speech(&scores);
    let mut cues = Vec::new();
    let mut text = Vec::new();
    let mut start = 0;
    let mut next = Next::Start;
    let mut confidence = 0.;
    let mut words = 0;
    let mut tokens = Vec::new();
    let mut token = TRANSCRIBE as usize;
    for position in 2..CONTEXT - 1 {
        predict(position, token, next, &mut scores)?;
        suppress_loop(&mut scores, &tokens);
        token = choose(&scores, next, start, frames);
        ensure!(scores[token].is_finite(), "invalid speech prediction");
        if token == END {
            break;
        }
        if token >= TIMES {
            let frame = (token - TIMES).min(frames);
            if !text.is_empty() {
                cues.push(cue(start, frame, &text));
                text.clear();
                tokens.clear();
                next = Next::Boundary;
                if frame == frames {
                    break;
                }
            } else {
                next = Next::Word;
            }
            start = frame;
        } else {
            if quiet {
                let peak = scores[token];
                confidence -= scores[..=END]
                    .iter()
                    .map(|&v| (v - peak).exp())
                    .sum::<f32>()
                    .ln();
                words += 1;
            }
            text.extend_from_slice(&model.vocab[token]);
            next = Next::WordOrTime;
            tokens.push(token);
        }
    }
    if quiet && confidence < -(words as f32) {
        return Ok(Vec::new());
    }
    if !text.is_empty() && start * FRAME < samples {
        cues.push(cue(start, frames, &text));
    }
    Ok(cues)
}

fn cue(start: usize, end: usize, text: &[u8]) -> Cue {
    Cue {
        start: start * FRAME,
        end: end * FRAME,
        text: String::from_utf8_lossy(text).into_owned(),
    }
}

// Suppress the next repetition only. Ending the window here would lose
// subsequent dialogue. Each closing timestamp clears the text history.
fn suppress_loop(scores: &mut [f32], tokens: &[usize]) {
    for len in 4..=16.min(tokens.len() / 3) {
        let tail = &tokens[tokens.len() - 3 * len..];
        if tail[..2 * len] == tail[len..] {
            scores[tail[0]] = f32::NEG_INFINITY;
        }
    }
}

fn no_speech(logits: &[f32]) -> bool {
    let v = logits[NO_SPEECH as usize];
    if logits.iter().any(|&s| s > v) {
        return false;
    }
    logits.iter().map(|&s| (s - v).exp()).sum::<f32>() < 1. / 0.6
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    Start,
    Word,
    WordOrTime,
    Boundary,
}

fn best(scores: &[f32], start: usize, end: usize) -> usize {
    if start >= end || scores[start].is_nan() {
        return start;
    }
    // Preserve the first maximum when logits tie.
    let row = &scores[start..end];
    let peak = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    start + row.iter().position(|&x| x == peak).unwrap_or(0)
}

fn choose(scores: &[f32], next: Next, start: usize, frames: usize) -> usize {
    if next == Next::Start {
        return best(scores, TIMES, TIMES + 51.min(frames));
    }
    let text = if next == Next::Boundary {
        END
    } else {
        best(scores, 0, END + 1)
    };
    if next == Next::Word {
        return text;
    }
    // Require strictly positive duration and monotonic segments. The
    // extra v3 language token at the end is never a timestamp.
    let first = TIMES + start + usize::from(next == Next::WordOrTime);
    // Clip an overlong closing time to the last sample, but never start a
    // segment in the padding. The actual frame count includes a partial frame.
    let limit = TIMES
        + if next == Next::Boundary {
            frames
        } else {
            STEPS + 1
        };
    if first >= limit {
        return END;
    }
    let time = best(scores, first, limit);
    let peak = scores[time];
    if peak >= scores[text] {
        return time;
    }
    let mass = scores[first..limit]
        .iter()
        .map(|&s| (s - peak).exp())
        .sum::<f32>();
    if peak + mass.ln() > scores[text] {
        time
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_preserves_first_tie_and_rejects_a_nonfinite_first_score() {
        let mut row = vec![-3.; 1501];
        row[101] = 4.;
        row[1500] = 4.;
        assert_eq!(best(&row, 0, row.len()), 101);
        assert_eq!(best(&row, 102, row.len()), 1500);
        row[0] = f32::NAN;
        assert_eq!(best(&row, 0, row.len()), 0);
    }

    #[test]
    fn opening_timestamps_stop_before_audio_padding() {
        let mut scores = vec![-100.; 51866];
        scores[TIMES + 30] = 50.;
        scores[TIMES + 19] = 20.;
        scores[TIMES + 20] = 40.;
        scores[TIMES + STEPS + 1] = 100.; // v3 language token
        assert_eq!(choose(&scores, Next::Start, 0, 20), TIMES + 19);
        assert_eq!(choose(&scores, Next::Boundary, 18, 20), TIMES + 19);
        assert_eq!(choose(&scores, Next::Boundary, 20, 20), END);
        assert_eq!(choose(&scores, Next::Start, 0, 1), TIMES);
        assert_eq!(choose(&scores, Next::WordOrTime, 19, 20), TIMES + 30);
    }

    #[test]
    fn repeated_words_do_not_terminate_decoding() {
        let mut scores = [1.; 16];
        suppress_loop(&mut scores, &[1, 1, 1, 1]);
        assert_eq!(scores, [1.; 16]);
        suppress_loop(&mut scores, &[1, 2, 3, 4].repeat(3));
        assert_eq!(scores[1], f32::NEG_INFINITY);
        assert_eq!(scores[2], 1.);
    }
}
