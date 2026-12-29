//! A validated, read-only checkpoint. Both container formats use the same
//! row-major weights and the same inference path. Key projections have no bias.
use super::ggml;
use anyhow::{ensure, Context, Result};
use aprender::format::AprV2DequantExt;
use monarr_probe::decode::SpeechModel;
use std::collections::HashMap;
use whisper_apr::{
    audio::{MelConfig, MelFilterbank},
    format::{metadata_to_model_config, AprV2ReaderRef, ModelFamily},
    model::{AttentionType, AudioFrontend, PositionalEncoding},
    tokenizer::Vocabulary,
};

#[derive(Debug)]
pub(super) struct Weights {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub staged: HashMap<String, ggml::Packed>,
    pub tensors: HashMap<String, Vec<f32>>,
    pub vocab: Vec<Vec<u8>>,
    pub filters: Option<Vec<f32>>,
}

impl Weights {
    pub fn apr(data: &[u8], profile: SpeechModel) -> Result<Self> {
        let reader =
            AprV2ReaderRef::from_bytes(data).map_err(|_| anyhow::anyhow!("invalid APR model"))?;
        let config = metadata_to_model_config(reader.metadata());
        let width = profile.width;
        let layers = profile.encoder_layers;
        ensure!(
            matches!(profile.kind, 2 | 4)
                && config.model_family == ModelFamily::Whisper
                && config.audio_frontend == AudioFrontend::MelFilterbank
                && config.positional_encoding == PositionalEncoding::Sinusoidal
                && config.attention_type == AttentionType::Mha
                && config.n_audio_ctx == 1500
                && config.n_text_ctx == 448
                && config.n_audio_state as usize == width
                && config.n_text_state as usize == width
                && config.n_audio_head as usize == width / 64
                && config.n_text_head as usize == width / 64
                && config.n_audio_layer as usize == layers
                && config.n_text_layer as usize == layers
                && config.n_mels == 80
                && config.n_vocab == 51865,
            "expected the selected multilingual APR model"
        );
        // A language-only APR checkpoint can omit the text vocabulary.
        // Reject corrupt data even for this mode, and never invent words.
        let vocab = if reader.get_tensor("__vocab__").is_some() {
            let raw = reader
                .get_tensor_data("__vocab__")
                .context("invalid APR vocabulary")?;
            ensure!(
                (8..=16 * 1024 * 1024).contains(&raw.len()),
                "invalid APR vocabulary size"
            );
            let tokens = u32::from_le_bytes(raw[..4].try_into()?);
            let merges = u32::from_le_bytes(raw[4..8].try_into()?);
            ensure!(
                (50257..=51865).contains(&tokens) && merges <= 51865,
                "invalid APR token counts"
            );
            let vocab = Vocabulary::from_bytes(raw).context("invalid APR vocabulary")?;
            (0..50257)
                .map(|index| {
                    vocab
                        .get_bytes(index)
                        .context("missing APR token")
                        .map(<[u8]>::to_vec)
                })
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        let filters = if let Some(mels) = reader.get_tensor("__mel_filters__") {
            ensure!(mels.shape == [80, 201], "invalid APR mel filterbank");
            let values = reader
                .get_tensor_as_f32("__mel_filters__")
                .context("missing APR filters")?;
            ensure!(
                values.len() == 80 * 201 && super::math::all_finite(&values),
                "invalid APR filters"
            );
            Some(values)
        } else {
            None
        };
        let mut tensors = HashMap::new();
        for (name, shape) in ggml::schema(width, layers, layers, 80, 51865).into_values() {
            let aliases: &[&str] = match name.as_str() {
                "encoder.positional_embedding" => &["encoder.embed_positions.weight"],
                "decoder.positional_embedding" => &["decoder.embed_positions.weight"],
                "decoder.token_embedding.weight" => {
                    &["decoder.embed_tokens.weight", "decoder.token_embedding"]
                }
                _ => &[],
            };
            let key = aliases
                .iter()
                .copied()
                .find(|alias| reader.get_tensor(alias).is_some())
                .unwrap_or(&name);
            let tensor = reader.get_tensor(key).context("missing APR tensor")?;
            ensure!(tensor.shape == shape, "incorrect APR tensor shape");
            let values = reader
                .get_tensor_as_f32(key)
                .context("invalid APR tensor")?;
            ensure!(
                values.len() == shape.iter().product::<usize>() && super::math::all_finite(&values),
                "invalid APR tensor content"
            );
            tensors.insert(name, values);
        }
        Ok(Self {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            staged: HashMap::new(),
            tensors,
            vocab,
            filters,
        })
    }

    fn take(&mut self, name: &str) -> Result<Vec<f32>> {
        self.tensors
            .remove(name)
            .with_context(|| format!("missing speech weight {name}"))
    }

    fn linear(&mut self, name: &str) -> Result<Linear> {
        let key = format!("{name}.weight");
        Ok(Linear {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            staged: self.staged.remove(&key).unwrap_or_default(),
            weights: self.take(&key)?,
            bias: if name.ends_with(".k_proj") {
                Vec::new()
            } else {
                self.take(&format!("{name}.bias"))?
            },
        })
    }

    fn norm(&mut self, name: &str) -> Result<Norm> {
        Ok(Norm {
            scale: self.take(&format!("{name}.weight"))?,
            bias: self.take(&format!("{name}.bias"))?,
        })
    }

    fn attention(&mut self, prefix: &str) -> Result<Attention> {
        Ok(Attention {
            norm: self.norm(&format!("{prefix}_layer_norm"))?,
            query: self.linear(&format!("{prefix}.q_proj"))?,
            key: self.linear(&format!("{prefix}.k_proj"))?,
            value: self.linear(&format!("{prefix}.v_proj"))?,
            output: self.linear(&format!("{prefix}.out_proj"))?,
        })
    }

    fn block(&mut self, name: &str) -> Result<Block> {
        Ok(Block {
            attention: self.attention(&format!("{name}.self_attn"))?,
            norm: self.norm(&format!("{name}.final_layer_norm"))?,
            up: self.linear(&format!("{name}.fc1"))?,
            down: self.linear(&format!("{name}.fc2"))?,
        })
    }
}

pub(super) struct Norm {
    pub scale: Vec<f32>,
    pub bias: Vec<f32>,
}

pub(super) struct Linear {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub staged: ggml::Packed,
    pub weights: Vec<f32>,
    pub bias: Vec<f32>,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) fn matrix_len(data: &[f32], blocks: &ggml::Packed) -> usize {
    if blocks.is_empty() {
        data.len()
    } else {
        blocks.elements()
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Linear {
    pub fn elements(&self) -> usize {
        matrix_len(&self.weights, &self.staged)
    }
}

pub(super) struct Attention {
    pub norm: Norm,
    pub query: Linear,
    pub key: Linear,
    pub value: Linear,
    pub output: Linear,
}

pub(super) struct Block {
    pub attention: Attention,
    pub norm: Norm,
    pub up: Linear,
    pub down: Linear,
}

pub(super) struct Model {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    embedding_rows: usize,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub staged_embedding: ggml::Packed,
    pub width: usize,
    pub mel: MelFilterbank,
    pub conv: [Linear; 2],
    pub positions: Vec<f32>,
    pub encoder: Vec<Block>,
    pub post: Norm,
    pub embedding: Vec<f32>,
    pub start_token: u32,
    pub text_positions: Vec<f32>,
    pub decoder: Vec<(Block, Attention)>,
    pub output: Norm,
    pub vocab: Vec<Vec<u8>>,
}

impl Model {
    pub fn new(mut weights: Weights, profile: SpeechModel, detect: bool) -> Result<Self> {
        let config = MelConfig {
            n_mels: profile.mels,
            ..MelConfig::whisper()
        };
        let mel = match weights.filters.take() {
            Some(data) => MelFilterbank::from_filters(data, &config),
            None => MelFilterbank::new(&config),
        };
        let encoder = (0..profile.encoder_layers)
            .map(|i| weights.block(&format!("encoder.layers.{i}")))
            .collect::<Result<_>>()?;
        let decoder = (0..profile.decoder_layers)
            .map(|i| {
                let name = format!("decoder.layers.{i}");
                Ok((
                    weights.block(&name)?,
                    weights.attention(&format!("{name}.encoder_attn"))?,
                ))
            })
            .collect::<Result<_>>()?;
        let mut embedding = weights.take("decoder.token_embedding.weight")?;
        let mut start_token = whisper_apr::tokenizer::special_tokens::SOT;
        if detect {
            // Base classification consumes the start row and projects only
            // the 99 language rows immediately after it. Drop the unused
            // text vocabulary before constructing either backend's caches.
            let rows = super::language_rows(embedding.len() / profile.width)?;
            ensure!(profile.kind == 2, "multilingual Base model required");
            if rows.start > 1 {
                // An APR checkpoint is loaded with its full vocabulary.
                embedding =
                    embedding[(rows.start - 1) * profile.width..rows.end * profile.width].to_vec();
            }
            start_token = 0;
            weights.vocab = Vec::new();
        }
        Ok(Self {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            embedding_rows: if detect {
                embedding.len() / profile.width
            } else {
                profile.tokens
            },
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            staged_embedding: weights
                .staged
                .remove("decoder.token_embedding.weight")
                .unwrap_or_default(),
            width: profile.width,
            mel,
            conv: [
                weights.linear("encoder.conv1")?,
                weights.linear("encoder.conv2")?,
            ],
            positions: weights.take("encoder.positional_embedding")?,
            encoder,
            post: weights.norm("encoder.layer_norm")?,
            embedding,
            start_token,
            text_positions: weights.take("decoder.positional_embedding")?,
            decoder,
            output: weights.norm("decoder.layer_norm")?,
            vocab: weights.vocab,
        })
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Model {
    pub fn embedding_rows(&self) -> usize {
        self.embedding_rows
    }

    // Visit exactly the GGML matrix tensors. Convolutions, positions,
    // normalizations and biases are always available on the CPU.
    fn matrices(&mut self, mut visit: impl FnMut(&mut Vec<f32>, &mut ggml::Packed)) {
        visit(&mut self.embedding, &mut self.staged_embedding);
        let mut projection = |layer: &mut Linear| visit(&mut layer.weights, &mut layer.staged);
        for block in self
            .encoder
            .iter_mut()
            .chain(self.decoder.iter_mut().map(|(b, _)| b))
        {
            projection(&mut block.up);
            projection(&mut block.down);
        }
        for attention in self.encoder.iter_mut().map(|b| &mut b.attention).chain(
            self.decoder
                .iter_mut()
                .flat_map(|(b, cross)| [&mut b.attention, cross]),
        ) {
            projection(&mut attention.query);
            projection(&mut attention.key);
            projection(&mut attention.value);
            projection(&mut attention.output);
        }
    }

    pub fn discard_backup(&mut self) {
        self.matrices(|_, blocks| *blocks = ggml::Packed::Empty);
    }

    pub fn prepare_cpu(&mut self) -> Result<()> {
        if self.staged_embedding.is_empty() {
            return Ok(());
        }
        // The device was dropped before entering this method. Reclaim
        // each backup as soon as its expanded CPU matrix is complete.
        let mut growth = 0u64;
        let mut peak = 0u64;
        self.matrices(|data, blocks| {
            let expanded = matrix_len(data, blocks) as u64 * 4;
            peak = peak.max(growth + expanded);
            growth += expanded - blocks.bytes().len() as u64;
        });
        let workspace = super::cpu_workspace(self.width, self.decoder.len());
        super::check_memory(peak.max(growth + workspace))?;
        self.matrices(|data, blocks| {
            *data = blocks.expand();
            *blocks = ggml::Packed::Empty;
        });
        Ok(())
    }
}
