//! Matroska has already split these streams into packets. Feeding the
//! original demuxer's packets to the decoder keeps lacing, seek and padding
//! on the same timeline as the other playback codecs.
use anyhow::{bail, ensure, Context, Result};
use containr::Track;
use symphonia::core::{
    audio::SampleBuffer,
    checksum::Crc16Ansi,
    codecs::{CodecParameters, Decoder, DecoderOptions, CODEC_TYPE_FLAC, CODEC_TYPE_MP3},
    formats::Packet,
    io::Monitor,
};

enum Codec {
    Flac(Box<dyn Decoder>),
    Layer3(Box<dyn Decoder>),
    Pcm(usize),
}

pub(super) struct BlockDecoder {
    codec: Codec,
    channels: u16,
    rate: u32,
}

impl BlockDecoder {
    pub(super) fn new(track: &Track, rate: u32, channels: u16) -> Result<Self> {
        let header = track.matroska.as_ref().context("missing Matroska track")?;
        let audio = header.audio.as_ref().context("missing Matroska audio")?;
        ensure!(
            audio.sampling_frequency == f64::from(rate)
                && audio
                    .output_sampling_frequency
                    .is_none_or(|hz| hz == f64::from(rate)),
            "inconsistent audio clocks"
        );
        let mut params = CodecParameters::new();
        params.with_sample_rate(rate);
        let codec = match track.codec_id() {
            Some("A_FLAC") => {
                let data = header
                    .codec_private
                    .as_deref()
                    .context("missing FLAC initialization")?;
                // Only pass the fixed-size first STREAMINFO block to Symphonia.
                ensure!(
                    data.starts_with(b"fLaC")
                        && data.len() >= 42
                        && data[4] & 0x7f == 0
                        && data[5..8] == [0, 0, 34],
                    "invalid FLAC initialization"
                );
                let info = &data[8..42];
                let packed = u64::from_be_bytes(info[10..18].try_into()?);
                let bits = ((packed >> 36) & 31) + 1;
                ensure!(
                    packed >> 44 == u64::from(rate)
                        && ((packed >> 41) & 7) + 1 == u64::from(channels)
                        && matches!(bits, 16 | 24)
                        && audio.bit_depth.is_none_or(|n| n == bits),
                    "FLAC header disagrees with audio description"
                );
                params
                    .for_codec(CODEC_TYPE_FLAC)
                    .with_extra_data(info.into());
                Codec::Flac(
                    symphonia::default::get_codecs().make(&params, &DecoderOptions::default())?,
                )
            }
            Some("A_MPEG/L3") => {
                ensure!(channels <= 2, "invalid MP3 channel count");
                params.for_codec(CODEC_TYPE_MP3);
                Codec::Layer3(
                    symphonia::default::get_codecs().make(&params, &DecoderOptions::default())?,
                )
            }
            Some("A_PCM/INT/LIT") => {
                // PCM channel assignment beyond stereo is not unambiguous.
                ensure!(channels <= 2, "unsupported PCM channel order");
                let bits = audio.bit_depth.context("missing PCM bit depth")?;
                ensure!(matches!(bits, 16 | 24 | 32), "unsupported PCM precision");
                Codec::Pcm((bits / 8) as usize)
            }
            _ => bail!("unsupported Matroska audio"),
        };
        Ok(Self {
            codec,
            rate,
            channels,
        })
    }

    pub(super) fn decode(&mut self, data: Vec<u8>) -> Result<Vec<i16>> {
        let channels = usize::from(self.channels);
        let (decoder, expected) = match &mut self.codec {
            Codec::Pcm(width) => {
                let width = *width;
                ensure!(
                    !data.is_empty() && data.len().is_multiple_of(width * channels),
                    "incomplete PCM block"
                );
                return stereo(
                    data.chunks_exact(width)
                        .map(|s| i16::from_le_bytes([s[width - 2], s[width - 1]]))
                        .collect(),
                    channels,
                );
            }
            Codec::Flac(decoder) => {
                // Symphonia normally verifies CRC-16 in its FLAC demuxer.
                // Matroska bypasses that demuxer, so check each block here.
                let mut crc = Crc16Ansi::new(0);
                crc.process_buf_bytes(&data);
                ensure!(data.len() >= 8 && crc.crc() == 0, "bad FLAC frame checksum");
                (decoder, None)
            }
            Codec::Layer3(decoder) => {
                let samples = crate::mp3::packet_samples(&data, self.rate, self.channels)
                    .context("invalid Layer III packet size, rate or channels")?;
                (decoder, Some(samples))
            }
        };
        let packet = Packet::new_from_boxed_slice(0, 0, 0, data.into_boxed_slice());
        let decoded = decoder.decode(&packet)?;
        let spec = *decoded.spec();
        ensure!(
            spec.rate == self.rate
                && spec.channels.count() == channels
                && (1..=65535).contains(&decoded.frames())
                && expected.is_none_or(|n| decoded.frames() == n),
            "decoded audio disagrees with its track"
        );
        let mut samples = SampleBuffer::<i16>::new(decoded.frames() as u64, spec);
        samples.copy_interleaved_ref(decoded);
        stereo(samples.samples().to_vec(), channels)
    }
}

fn stereo(samples: Vec<i16>, channels: usize) -> Result<Vec<i16>> {
    if channels == 2 {
        return Ok(samples);
    }
    let mut out = Vec::with_capacity(samples.len() / channels * 2);
    for frame in samples.chunks_exact(channels) {
        let ch = |n: usize| f64::from(frame[n]);
        let (left, right) = match channels {
            1 => (ch(0), ch(0)),
            // Symphonia emits FLAC in speaker mask order. Omit LFE.
            3 => super::mix(ch(0), ch(1), ch(2), 0., 0.),
            4 => super::mix(ch(0), ch(1), 0., ch(2), ch(3)),
            5 => super::mix(ch(0), ch(1), ch(2), ch(3), ch(4)),
            6 => super::mix(ch(0), ch(1), ch(2), ch(4), ch(5)),
            7 => super::mix(
                ch(0),
                ch(1),
                ch(2),
                ch(5) + 0.5 * ch(4),
                ch(6) + 0.5 * ch(4),
            ),
            8 => super::mix(ch(0), ch(1), ch(2), ch(4) + ch(6), ch(5) + ch(7)),
            _ => bail!("unsupported channel layout"),
        };
        out.extend_from_slice(&[left.round() as i16, right.round() as i16]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{audio::Stereo, input::Input};
    use std::{fs::File, path::Path};

    // The same locally generated 610 Hz mono tone as FLAC, MP3 and PCM.
    // 12,000 samples at 48 kHz. MP3 includes encoder delay and discard padding.
    #[test]
    fn native_matroska_audio_blocks() -> Result<()> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/audio-blocks.mka");
        let report = crate::verify::verify(File::open(&path)?, || false)?;
        assert_eq!(report["audio_tracks"], 3);
        let mut decoded = Vec::new();
        for n in 0..3 {
            let mut reader = Stereo::open(File::open(&path)?, n, 0.)?;
            let mut audio = Vec::new();
            while let Some(block) = reader.next()? {
                audio.extend(block);
            }
            ensure!(audio.len() >= 24_000 && audio.len() < 30_000);
            ensure!(audio.as_chunks::<2>().0.iter().all(|[l, r]| l == r));
            ensure!(audio.iter().any(|&v| v.unsigned_abs() > 3000));
            decoded.push(audio);
        }
        assert_eq!(decoded[0], decoded[2], "FLAC and PCM must be identical");
        let mut input = Input::open(File::open(&path)?)?;
        for track in input.tracks().to_vec() {
            let mut decoder = BlockDecoder::new(&track, 48_000, 1)?;
            let packet = input
                .packets(track.id)?
                .next()
                .context("missing packet")??;
            let mut bytes = input.read(&packet)?;
            bytes.pop();
            ensure!(
                decoder.decode(bytes).is_err(),
                "accepted a short audio packet"
            );
        }
        Ok(())
    }
}
