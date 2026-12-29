//! Incremental decoder. Only the valid prefix of the text cache is attended,
//! so starting at position zero also starts a fresh audio window.
use super::super::model::{Linear, Model, Norm};
use super::{Arena, Pass, Weights};

pub(super) const ENTRIES: &[&str] = &[
    "dec_predict",
    "dec_norm",
    "dec_project",
    "dec_attend",
    "dec_merge",
];
const FRAMES: u32 = 1500;
const CONTEXT: u32 = super::super::decoder::CONTEXT as u32;
const HEAD: u32 = 64;
const TILE: u32 = 32;
const PARTIAL: u32 = HEAD + 4; // weighted values plus peak and denominator

#[derive(Clone, Copy)]
struct Projection {
    weights: u32,
    bias: u32,
}

impl Projection {
    fn new<'a>(w: &mut Weights<'a>, matrices: &mut Weights<'a>, layer: &'a Linear) -> Self {
        Self {
            weights: matrices.matrix(&layer.weights, &layer.staged),
            bias: w.add(&layer.bias),
        }
    }
}

struct Layer {
    text_norm: [u32; 2],
    query: Projection,
    key: Projection,
    value: Projection,
    text_out: Projection,
    audio_norm: [u32; 2],
    audio_query: Projection,
    audio_out: Projection,
    feed_norm: [u32; 2],
    up: Projection,
    down: Projection,
    text: (u32, u32),
    audio: (u32, u32),
}

pub(super) struct Decoder {
    pub(super) logits: u32,
    /// Number of floats in a score row, including padding and the next-token hint.
    pub(super) pitch: u32,
    width: u32,
    vocab: u32,
    embedding: u32,
    positions: u32,
    layers: Vec<Layer>,
    output: [u32; 2],
    state: u32,
    norm: u32,
    query: u32,
    hidden: u32,
    partials: u32,
}

impl Decoder {
    pub(super) fn new<'a>(
        model: &'a Model,
        w: &mut Weights<'a>,
        matrices: &mut Weights<'a>,
        x: &mut Arena,
        audio: &[(u32, u32)],
    ) -> Self {
        let n = model.width as u32;
        let vocab = model.embedding_rows() as u32;
        let norm = |w: &mut Weights<'a>, layer: &'a Norm| [w.add(&layer.scale), w.add(&layer.bias)];
        assert_eq!(model.decoder.len(), audio.len());
        let layers = model
            .decoder
            .iter()
            .zip(audio)
            .map(|((block, cross), &audio)| {
                let text = &block.attention;
                Layer {
                    text_norm: norm(w, &text.norm),
                    query: Projection::new(w, matrices, &text.query),
                    key: Projection::new(w, matrices, &text.key),
                    value: Projection::new(w, matrices, &text.value),
                    text_out: Projection::new(w, matrices, &text.output),
                    audio_norm: norm(w, &cross.norm),
                    audio_query: Projection::new(w, matrices, &cross.query),
                    audio_out: Projection::new(w, matrices, &cross.output),
                    feed_norm: norm(w, &block.norm),
                    up: Projection::new(w, matrices, &block.up),
                    down: Projection::new(w, matrices, &block.down),
                    text: (x.alloc(CONTEXT * n), x.alloc(CONTEXT * n)),
                    audio,
                }
            })
            .collect();
        let pitch = vocab.next_multiple_of(4) + 4;
        Self {
            pitch,
            logits: x.alloc(pitch * super::BATCH),
            width: n,
            vocab,
            embedding: matrices.matrix(&model.embedding, &model.staged_embedding),
            positions: w.add(&model.text_positions),
            layers,
            output: norm(w, &model.output),
            state: x.alloc(n),
            norm: x.alloc(n),
            query: x.alloc(n),
            hidden: x.alloc(4 * n),
            partials: x.alloc((n / HEAD) * FRAMES.div_ceil(TILE) * PARTIAL),
        }
    }

    fn attend(&self, pass: &mut Pass<'_>, (keys, values): (u32, u32), steps: u32) {
        let tiles = steps.div_ceil(TILE);
        let heads = self.width / HEAD;
        pass.dispatch(
            "dec_attend",
            &[
                self.width,
                steps,
                tiles,
                self.query,
                keys,
                values,
                self.partials,
            ],
            [tiles, heads, 1],
        );
        pass.dispatch(
            "dec_merge",
            &[self.partials, tiles, self.hidden],
            [HEAD / 4, heads, 1],
        );
    }

    pub(super) fn step(&self, pass: &mut Pass<'_>, position: u32, token: u32, output: Option<u32>) {
        let n = self.width;
        let at = position * n;
        let row = output.unwrap_or_default();
        let logits = self.logits + row * self.pitch;
        // The first step always uses the CPU's token. Later steps read
        // the suggestion in the previous score row's final vector.
        let id = if row == 0 { 0 } else { logits / 4 - 1 };
        let normalize = |pass: &mut Pass<'_>, [scale, bias]: [u32; 2], first: bool| {
            pass.dispatch(
                "dec_norm",
                &[
                    n,
                    self.state,
                    self.norm,
                    scale,
                    bias,
                    u32::from(first),
                    self.embedding + if row == 0 { token * n } else { 0 },
                    self.positions + at,
                    id,
                    self.vocab,
                ],
                [1, 1, 1],
            );
        };
        // One projection dispatch can also write the current token's K and V.
        let project =
            |pass: &mut Pass<'_>, src, cols, rows: u32, op, outputs: &[(u32, Projection)]| {
                let mut params = [0; 16];
                params[..4].copy_from_slice(&[src, cols, rows, op]);
                for (p, &(dst, layer)) in params[4..].as_chunks_mut::<4>().0.iter_mut().zip(outputs)
                {
                    p[..3].copy_from_slice(&[dst, layer.weights, layer.bias]);
                }
                pass.dispatch(
                    "dec_project",
                    &params,
                    [rows.div_ceil(4), outputs.len() as u32, 1],
                );
            };
        const PLAIN: u32 = 0;
        const RESIDUAL: u32 = 1;
        const GELU: u32 = 2;
        for (i, layer) in self.layers.iter().enumerate() {
            normalize(pass, layer.text_norm, i == 0);
            project(
                pass,
                self.norm,
                n,
                n,
                PLAIN,
                &[
                    (self.query, layer.query),
                    (layer.text.0 + at, layer.key),
                    (layer.text.1 + at, layer.value),
                ],
            );
            self.attend(pass, layer.text, position + 1);
            project(
                pass,
                self.hidden,
                n,
                n,
                RESIDUAL,
                &[(self.state, layer.text_out)],
            );
            normalize(pass, layer.audio_norm, false);
            project(
                pass,
                self.norm,
                n,
                n,
                PLAIN,
                &[(self.query, layer.audio_query)],
            );
            self.attend(pass, layer.audio, FRAMES);
            project(
                pass,
                self.hidden,
                n,
                n,
                RESIDUAL,
                &[(self.state, layer.audio_out)],
            );
            normalize(pass, layer.feed_norm, false);
            project(pass, self.norm, n, 4 * n, GELU, &[(self.hidden, layer.up)]);
            project(
                pass,
                self.hidden,
                4 * n,
                n,
                RESIDUAL,
                &[(self.state, layer.down)],
            );
        }
        if output.is_some() {
            normalize(pass, self.output, false);
            let vocab = Projection {
                weights: self.embedding,
                bias: u32::MAX,
            };
            project(pass, self.norm, n, self.vocab, PLAIN, &[(logits, vocab)]);
        }
    }
}
