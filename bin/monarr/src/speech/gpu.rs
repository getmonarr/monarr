//! Keep acoustic and text transformer weights on the Apple GPU between windows.
//! The CPU still handles audio features, token selection and cue boundaries.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use super::ggml::{block_bytes, Packed};
use super::model::Model;
use anyhow::{ensure, Context, Result};
use futures::executor::block_on;
use wgpu::{Buffer, BufferUsages as Usage, ComputePipeline, Device, Queue};
use whisper_apr::tokenizer::special_tokens::{EOT, TIMESTAMP_BASE};

mod decoder;
mod encoder;

// Decode several consecutive tokens before synchronizing the CPU and GPU.
// The CPU still applies the full selection policy to every row. If it
// chooses a different token, ignore later rows and overwrite that cache
// position on the next step. Attention only reads the valid prefix.
const BATCH: u32 = 4;
#[derive(Default)]
pub(super) struct Batch {
    rows: Vec<f32>,
    next: usize,
}

impl Batch {
    fn matches(&self, token: u32) -> bool {
        self.next < self.rows.len() && self.next >= 4 && self.rows[self.next - 4] == token as f32
    }
}

fn check_scores(scores: &[f32]) -> Result<()> {
    ensure!(super::math::all_finite(scores), "invalid GPU speech scores");
    Ok(())
}

const SOURCE: &str = concat!(
    include_str!("gpu/common.wgsl"),
    "\n",
    include_str!("gpu/encoder.wgsl"),
    "\n",
    include_str!("gpu/decoder.wgsl")
);

#[derive(Default)]
struct Arena(u32);

impl Arena {
    // All layout arithmetic here is bounded by the validated model dimensions.
    // Addresses count logical scalars, including in the packed matrix buffer.
    fn alloc(&mut self, len: u32) -> u32 {
        let start = self.0;
        self.0 += len.next_multiple_of(4);
        start
    }

    fn bytes(&self) -> u64 {
        u64::from(self.0) * 4
    }
}

#[derive(Default)]
struct Weights<'a> {
    arena: Arena,
    parts: Vec<(u32, &'a [f32])>,
    // Byte width of 32 compact matrix values. Dense storage leaves this zero.
    block_stride: u64,
    blocks: Vec<(u32, &'a [u8])>,
}

impl<'a> Weights<'a> {
    fn matrix(&mut self, data: &'a [f32], blocks: &'a Packed) -> u32 {
        if blocks.is_empty() {
            return self.add(data);
        }
        let addr = self
            .arena
            .alloc(super::model::matrix_len(data, blocks) as u32);
        self.blocks.push((addr, blocks.bytes()));
        addr
    }

    fn add(&mut self, data: &'a [f32]) -> u32 {
        if data.is_empty() {
            return u32::MAX;
        }
        let addr = self.arena.alloc(data.len() as u32);
        self.parts.push((addr, data));
        addr
    }

    fn byte_offset(&self, address: u32) -> u64 {
        if self.block_stride != 0 {
            // The input dimension of every packed matrix is a multiple of 32.
            u64::from(address) / 32 * self.block_stride
        } else {
            u64::from(address) * 4
        }
    }

    fn bytes(&self) -> u64 {
        self.byte_offset(self.arena.0)
    }

    fn upload(self, device: &Device) -> Result<Buffer> {
        let weights = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: self.bytes(),
            // Directly map shared Metal storage. A staging copy would
            // temporarily duplicate the entire set of model weights.
            usage: Usage::STORAGE | Usage::MAP_WRITE,
            mapped_at_creation: true,
        });
        {
            let mut view = weights.slice(..).get_mapped_range_mut()?;
            if !self.blocks.is_empty() {
                ensure!(self.parts.is_empty(), "mixed GPU matrix formats");
                for &(addr, src) in &self.blocks {
                    let offset = self.byte_offset(addr) as usize;
                    view.slice(offset..offset + src.len()).copy_from_slice(src);
                }
            } else {
                for (addr, src) in self.parts {
                    let offset = addr as usize * 4;
                    let data = bytemuck::cast_slice(src);
                    view.slice(offset..offset + data.len())
                        .copy_from_slice(data);
                }
            }
        }
        weights.unmap();
        Ok(weights)
    }
}

struct Pass<'a> {
    inner: wgpu::ComputePass<'a>,
    programs: &'a HashMap<&'static str, ComputePipeline>,
}

impl Pass<'_> {
    fn dispatch(&mut self, entry: &'static str, params: &[u32], groups: [u32; 3]) {
        let mut data = [0u32; 16];
        data[..params.len()].copy_from_slice(params);
        self.inner.set_pipeline(&self.programs[entry]);
        self.inner.set_immediates(0, bytemuck::bytes_of(&data));
        self.inner
            .dispatch_workgroups(groups[0], groups[1], groups[2]);
    }
}

pub(super) struct Gpu {
    device: Device,
    queue: Queue,
    error: Arc<AtomicBool>,
    programs: HashMap<&'static str, ComputePipeline>,
    bindings: wgpu::BindGroup,
    scratch: Buffer,
    staging: Buffer,
    encoder: encoder::Encoder,
    decoder: decoder::Decoder,
}

impl Gpu {
    pub(super) fn new(model: &Model) -> Result<Self> {
        ensure!(
            matches!(model.width, 384 | 512 | 768 | 1024 | 1280)
                && model.encoder.len() <= 32
                && model.decoder.len() <= 32,
            "unsupported GPU speech model"
        );
        let mut weights = Weights::default();
        // Dense models separate the encoder and decoder to respect Metal's
        // 4 GiB binding limit. All half or quantized matrices fit in one
        // packed buffer. Biases and norms are always F32.
        let (matrix_type, block_stride) = match model.staged_embedding {
            Packed::Empty => (0, 0),
            Packed::Half(_) => (1, 64),
            Packed::Quant { dtype, .. } => (dtype, block_bytes(dtype) as u64),
        };
        let mut matrices = Weights {
            block_stride,
            ..Weights::default()
        };
        let mut x = Arena::default();
        let encoder = encoder::Encoder::new(model, &mut weights, &mut matrices, &mut x);
        let decoder =
            decoder::Decoder::new(model, &mut weights, &mut matrices, &mut x, &encoder.audio);
        // Apple Silicon shares physical memory between the processor and
        // GPU. Check available memory after the checkpoint is resident
        // and before allocating a second copy for the device.
        super::check_memory(weights.bytes() + matrices.bytes() + x.bytes())?;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::METAL,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))?;
        let features = wgpu::Features::IMMEDIATES
            | wgpu::Features::SUBGROUP
            | wgpu::Features::COMPUTE_PIPELINE_SUBGROUP_SIZE
            | wgpu::Features::MAPPABLE_PRIMARY_BUFFERS;
        let size = weights
            .bytes()
            .max(matrices.bytes())
            .max(x.bytes())
            .max(256 << 20);
        let limits = wgpu::Limits {
            max_immediate_size: 64,
            max_buffer_size: size,
            max_storage_buffer_binding_size: size,
            ..wgpu::Limits::default()
        };
        ensure!(
            adapter.features().contains(features) && limits.check_limits(&adapter.limits()),
            "unsupported GPU"
        );
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: features,
            required_limits: limits,
            ..Default::default()
        }))?;
        let error = Arc::new(AtomicBool::new(false));
        let flag = error.clone();
        device.on_uncaptured_error(Arc::new(move |_: wgpu::Error| {
            flag.store(true, Ordering::Release);
        }));
        let flag = error.clone();
        device.set_device_lost_callback(move |_, _| flag.store(true, Ordering::Release));

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[0, 1, 2].map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage {
                        read_only: binding != 1,
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }),
        });
        let pipeline = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 64,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SOURCE.into()),
        });
        ensure!(!error.load(Ordering::Acquire), "shader validation failed");
        let mut programs = HashMap::new();
        let precision = [("matrix_type", matrix_type as f64)];
        for &name in encoder::ENTRIES.iter().chain(decoder::ENTRIES) {
            let kernel = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(name),
                layout: Some(&pipeline),
                module: &module,
                entry_point: Some(name),
                // Every member of both shared tiles is explicitly written
                // before the first barrier, including the tail of each panel.
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: if matches!(name, "dec_project" | "dec_norm" | "enc_mul") {
                        &precision
                    } else {
                        &[]
                    },
                    zero_initialize_workgroup_memory: name != "enc_mul",
                },
                cache: None,
            });
            ensure!(!error.load(Ordering::Acquire), "shader compilation failed");
            ensure!(
                kernel.get_subgroup_size() == Some(32),
                "unsupported GPU subgroup width"
            );
            programs.insert(name, kernel);
        }
        let weights = weights.upload(&device)?;
        let matrix_buffer = matrices.upload(&device)?;
        let scratch = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: x.bytes(),
            usage: Usage::STORAGE | Usage::COPY_DST | Usage::COPY_SRC,
            mapped_at_creation: false,
        });
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(decoder.pitch * BATCH) * 4,
            usage: Usage::MAP_READ | Usage::COPY_DST,
            mapped_at_creation: false,
        });
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: weights.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: scratch.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: matrix_buffer.as_entire_binding(),
                },
            ],
        });
        ensure!(!error.load(Ordering::Acquire), "GPU allocation failed");
        Ok(Self {
            device,
            queue,
            error,
            programs,
            bindings,
            scratch,
            staging,
            encoder,
            decoder,
        })
    }

    // Submit one command buffer per batch and read back its score rows.
    // Validate only rows reached by the real decoding path.
    fn run(&self, scores: &mut [f32], record: impl FnOnce(&mut Pass<'_>)) -> Result<()> {
        let mut cmd = self.device.create_command_encoder(&Default::default());
        {
            let inner = cmd.begin_compute_pass(&Default::default());
            let mut pass = Pass {
                inner,
                programs: &self.programs,
            };
            pass.inner.set_bind_group(0, &self.bindings, &[]);
            record(&mut pass);
        }
        let bytes = std::mem::size_of_val(scores) as u64;
        cmd.copy_buffer_to_buffer(
            &self.scratch,
            u64::from(self.decoder.logits) * 4,
            &self.staging,
            0,
            bytes,
        );
        let index = self
            .queue
            .submit([cmd.finish()])
            .context("GPU submission failed")?;
        let slice = self.staging.slice(..bytes);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let timeout = Duration::from_secs(30);
        self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(index),
            timeout: Some(timeout),
        })?;
        rx.recv_timeout(timeout)??;
        ensure!(!self.error.load(Ordering::Acquire), "GPU execution failed");
        bytemuck::cast_slice_mut(scores).copy_from_slice(&slice.get_mapped_range()?);
        self.staging.unmap();
        Ok(())
    }

    pub(super) fn start(&self, input: &[f32], token: u32, scores: &mut [f32]) -> Result<()> {
        self.queue.write_buffer(
            &self.scratch,
            u64::from(self.encoder.input) * 4,
            bytemuck::cast_slice(input),
        );
        self.run(scores, |pass| {
            self.encoder.encode(pass);
            self.decoder.step(pass, 0, token, Some(0));
        })?;
        check_scores(scores)
    }

    pub(super) fn prompt(&self, language: u32, task: u32, scores: &mut [f32]) -> Result<()> {
        self.run(scores, |pass| {
            self.decoder.step(pass, 1, language, None);
            self.decoder.step(pass, 2, task, Some(0));
        })?;
        check_scores(scores)
    }

    pub(super) fn step(
        &self,
        batch: &mut Batch,
        position: u32,
        token: u32,
        scores: &mut [f32],
    ) -> Result<()> {
        let pitch = self.decoder.pitch as usize;
        if !batch.matches(token) {
            let end = (super::decoder::CONTEXT - 1) as u32;
            ensure!(position < end, "speech position outside context");
            let count = BATCH.min(end - position);
            batch.rows.resize(count as usize * pitch, 0.);
            self.run(&mut batch.rows, |pass| {
                for row in 0..count {
                    self.decoder.step(pass, position + row, token, Some(row));
                    if row + 1 < count {
                        let logits = self.decoder.logits + row * self.decoder.pitch;
                        pass.dispatch(
                            "dec_predict",
                            &[logits / 4, scores.len() as u32, EOT, TIMESTAMP_BASE],
                            [1, 1, 1],
                        );
                    }
                }
            })?;
            batch.next = 0;
        }
        let from = batch.next;
        scores.copy_from_slice(&batch.rows[from..from + scores.len()]);
        batch.next += pitch;
        check_scores(scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_hint_can_reuse_the_next_score_row() {
        let mut batch = Batch::default();
        assert!(!batch.matches(0));
        batch.rows.resize(16, 0.);
        batch.rows[4] = 37.;
        // The last vector of each padded row stores a hint. The final row
        // has no successor, regardless of the previous contents of the slot.
        batch.next = 8;
        assert!(batch.matches(37));
        assert!(!batch.matches(38));
        batch.next = 16;
        assert!(!batch.matches(0));
    }
}
