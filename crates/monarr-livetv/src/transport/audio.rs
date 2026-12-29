//! Audio carried in a transport PES. Keep Dolby packets in recordings. A
//! browser can instead request stereo AAC generated from these same frames.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AudioKind {
    Aac,
    Ac3,
    Eac3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sound {
    Aac(Aac),
    Dolby {
        enhanced: bool,
        rate: u32,
        channels: u8,
        specific: [u8; 5],
    },
}

impl Sound {
    pub(super) fn samples(self) -> u64 {
        match self {
            Self::Aac(_) => 1024,
            Self::Dolby { .. } => 1536,
        }
    }
    pub(super) fn rate(self) -> u32 {
        match self {
            Self::Aac(a) => a.rate(),
            Self::Dolby { rate, .. } => rate,
        }
    }
    pub(super) fn channels(self) -> u8 {
        match self {
            Self::Aac(a) => a.channels,
            Self::Dolby { channels, .. } => channels,
        }
    }
    pub(super) fn mkv_codec(self) -> &'static str {
        match self {
            Self::Aac(_) => "A_AAC",
            Self::Dolby { enhanced: true, .. } => "A_EAC3",
            Self::Dolby { .. } => "A_AC3",
        }
    }

    /// ISO BMFF AudioSampleEntry with the codec-specific box from ETSI TS
    /// 102 366 Annex F. Only one independent full-rate program is accepted.
    pub(super) fn spec(self) -> mp4::TrackSpec {
        let (enhanced, rate, channels, specific) = match self {
            Self::Aac(aac) => return aac.spec(),
            Self::Dolby {
                enhanced,
                rate,
                channels,
                specific,
            } => (enhanced, rate, channels, specific),
        };
        let (codec, tag, data) = if enhanced {
            (b"ec-3", b"dec3", &specific[..])
        } else {
            (b"ac-3", b"dac3", &specific[..3])
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(44 + data.len() as u32).to_be_bytes());
        bytes.extend_from_slice(codec);
        for word in [
            0,
            1,
            0,
            0,
            (u32::from(channels) << 16) | 16,
            0,
            rate << 16,
            8 + data.len() as u32,
        ] {
            bytes.extend_from_slice(&word.to_be_bytes());
        }
        bytes.extend_from_slice(tag);
        bytes.extend_from_slice(data);
        mp4::TrackSpec::new(TrackKind::Audio, rate, mp4::SampleEntrySpec::Raw(bytes))
    }

    /// Return the decoder configuration, codec packet and consumed length.
    pub(super) fn frame(kind: AudioKind, bytes: &[u8]) -> Result<(Self, &[u8], usize)> {
        if kind == AudioKind::Aac {
            if bytes.len() < 8
                || bytes[0] != 255
                || bytes[1] & 0xf7 != 0xf1
                || bytes[2] >> 6 != 1
                || bytes[6] & 3 != 0
            {
                return Err("unsupported ADTS".into());
            }
            let aac = Aac {
                frequency: (bytes[2] >> 2) & 15,
                channels: ((bytes[2] & 1) << 2) | (bytes[3] >> 6),
            };
            if aac.frequency >= 13 || !(1..=6).contains(&aac.channels) {
                return Err("unsupported AAC configuration".into());
            }
            let len = ((bytes[3] as usize & 3) << 11)
                | ((bytes[4] as usize) << 3)
                | (bytes[5] as usize >> 5);
            let raw = bytes
                .get(7..len)
                .filter(|s| !s.is_empty())
                .ok_or("split ADTS frame")?;
            return Ok((Self::Aac(aac), raw, len));
        }
        if bytes.len() < 8 || !bytes.starts_with(&[0x0b, 0x77]) {
            return Err("bad Dolby sync".into());
        }
        let (len, sound) = match kind {
            AudioKind::Ac3 => {
                let info = oxideav_ac3::syncinfo::parse(bytes)?;
                let len = usize::try_from(info.frame_length)?;
                let b = oxideav_ac3::bsi::parse(bytes.get(5..len).ok_or("split AC-3 frame")?)?;
                if b.bsid > 8 {
                    return Err("unsupported AC-3 rate".into());
                }
                let specific = [
                    (info.fscod << 6) | (b.bsid << 1) | (b.bsmod >> 2),
                    (b.bsmod << 6)
                        | (b.acmod << 3)
                        | (u8::from(b.lfeon) << 2)
                        | (info.frmsizecod >> 4),
                    (info.frmsizecod >> 1) << 5,
                    0,
                    0,
                ];
                (
                    len,
                    Self::Dolby {
                        enhanced: false,
                        rate: info.sample_rate,
                        channels: b.nchans,
                        specific,
                    },
                )
            }
            AudioKind::Eac3 => {
                let len = (1 + usize::from(u16::from_be_bytes([bytes[2] & 7, bytes[3]]))) * 2;
                let b =
                    oxideav_ac3::eac3::bsi::parse(bytes.get(2..len).ok_or("split E-AC-3 frame")?)?;
                if b.strmtyp != oxideav_ac3::eac3::bsi::StreamType::Independent
                    || b.substreamid != 0
                    || b.num_blocks != 6
                    || b.fscod == 3
                    || !(11..=16).contains(&b.bsid)
                {
                    return Err("unsupported E-AC-3 program".into());
                }
                let kbps = (len as u64 * 8 * u64::from(b.sample_rate)).div_ceil(1536 * 1000);
                if kbps > 8191 {
                    return Err("invalid Dolby bitrate".into());
                }
                let [r0, r1] = ((kbps as u16) << 3).to_be_bytes();
                let specific = [
                    r0,
                    r1,
                    (b.fscod << 6) | (b.bsid << 1),
                    (b.bsmod.unwrap_or_default() << 4) | (b.acmod << 1) | u8::from(b.lfeon),
                    0,
                ];
                (
                    len,
                    Self::Dolby {
                        enhanced: true,
                        rate: b.sample_rate,
                        channels: b.nchans,
                        specific,
                    },
                )
            }
            AudioKind::Aac => unreachable!(),
        };
        let raw = bytes.get(..len).ok_or("incomplete Dolby frame")?;
        let crc = oxideav_ac3::decoder::verify_packet_crc(raw)?;
        if crc.crc1_ok == Some(false) || crc.crc2_ok != Some(true) {
            return Err("Dolby checksum failed".into());
        }
        Ok((sound, raw, len))
    }
}
