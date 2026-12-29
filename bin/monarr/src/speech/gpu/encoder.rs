//! Record the complete acoustic tower once, including decoder cross-attention
//! projections. The same schedule and storage serve each new audio window.
use super::super::model::{Linear, Model, Norm};
use super::{Arena, Pass, Weights};

pub(super) const ENTRIES: &[&str] = &["enc_norm", "enc_mul", "enc_softmax"];
const FRAMES: u32 = 1500;
const HEAD: u32 = 64;
const BATCH: u32 = 768; // Split queries only. Every row still sees all 1500 keys.

#[repr(u32)]
#[derive(Clone, Copy)]
enum Op {
    Linear,
    Residual,
    Gelu,
    Scores,
    Mix,
}

struct Job {
    entry: &'static str,
    params: [u32; 9],
    groups: [u32; 3],
}

pub(super) struct Encoder {
    pub(super) input: u32,
    pub(super) audio: Vec<(u32, u32)>,
    width: u32,
    jobs: Vec<Job>,
}

impl Encoder {
    pub(super) fn new<'a>(
        model: &'a Model,
        w: &mut Weights<'a>,
        matrices: &mut Weights<'a>,
        x: &mut Arena,
    ) -> Self {
        let d = model.width as u32;
        let size = FRAMES * d;
        let input = x.alloc(size);
        let norm = x.alloc(size);
        // Q, K, V and the mixed output are dead when the MLP needs 4× width.
        let hidden = x.alloc(4 * size);
        let [q, k, v, mixed] = [0, 1, 2, 3].map(|i| hidden + i * size);
        let heads = d / HEAD;
        let scores = x.alloc(heads * BATCH * FRAMES);
        let mut plan = Self {
            input,
            audio: Vec::new(),
            width: d,
            jobs: Vec::new(),
        };
        for layer in &model.encoder {
            let attn = &layer.attention;
            plan.norm(w, &attn.norm, norm);
            plan.project(w, matrices, &attn.query, norm, q, Op::Linear);
            plan.project(w, matrices, &attn.key, norm, k, Op::Linear);
            plan.project(w, matrices, &attn.value, norm, v, Op::Linear);
            for start in (0..FRAMES).step_by(BATCH as usize) {
                let rows = BATCH.min(FRAMES - start);
                let offset = start * d;
                plan.multiply(
                    [q + offset, k, scores, u32::MAX],
                    [rows, HEAD, FRAMES],
                    Op::Scores,
                );
                plan.jobs.push(Job {
                    entry: "enc_softmax",
                    params: [scores, 0, 0, 0, 0, 0, 0, 0, 0],
                    groups: [heads * rows, 1, 1],
                });
                plan.multiply(
                    [scores, v, mixed + offset, u32::MAX],
                    [rows, FRAMES, HEAD],
                    Op::Mix,
                );
            }
            plan.project(w, matrices, &attn.output, mixed, input, Op::Residual);
            plan.norm(w, &layer.norm, norm);
            plan.project(w, matrices, &layer.up, norm, hidden, Op::Gelu);
            plan.project(w, matrices, &layer.down, hidden, input, Op::Residual);
        }
        plan.norm(w, &model.post, norm);
        for (_, cross) in &model.decoder {
            let (key, value) = (x.alloc(size), x.alloc(size));
            plan.project(w, matrices, &cross.key, norm, key, Op::Linear);
            plan.project(w, matrices, &cross.value, norm, value, Op::Linear);
            plan.audio.push((key, value));
        }
        plan
    }

    fn norm<'a>(&mut self, w: &mut Weights<'a>, layer: &'a Norm, out: u32) {
        self.jobs.push(Job {
            entry: "enc_norm",
            params: [
                self.input,
                w.add(&layer.scale),
                w.add(&layer.bias),
                out,
                self.width,
                0,
                0,
                0,
                0,
            ],
            groups: [FRAMES, 1, 1],
        });
    }

    fn project<'a>(
        &mut self,
        w: &mut Weights<'a>,
        matrices: &mut Weights<'a>,
        layer: &'a Linear,
        src: u32,
        dst: u32,
        op: Op,
    ) {
        let cols = if matches!(op, Op::Gelu) {
            4 * self.width
        } else {
            self.width
        };
        let inner = layer.elements() as u32 / cols;
        let matrix = if layer.staged.is_empty() {
            w.add(&layer.weights)
        } else {
            matrices.matrix(&layer.weights, &layer.staged)
        };
        self.multiply(
            [src, matrix, dst, w.add(&layer.bias)],
            [FRAMES, inner, cols],
            op,
        );
    }

    fn multiply(&mut self, [a, b, c, bias]: [u32; 4], [m, k, n]: [u32; 3], op: Op) {
        let heads = if matches!(op, Op::Scores | Op::Mix) {
            self.width / HEAD
        } else {
            1
        };
        self.jobs.push(Job {
            entry: "enc_mul",
            params: [a, b, c, bias, m, k, n, op as u32, self.width],
            groups: [n.div_ceil(64), m.div_ceil(64), heads],
        });
    }

    pub(super) fn encode(&self, pass: &mut Pass<'_>) {
        for job in &self.jobs {
            pass.dispatch(job.entry, &job.params, job.groups);
        }
    }
}
