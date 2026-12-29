//! ISO BMFF initialization and movie fragments. A fragment contains one run per
//! track, with offsets relative to its moof. No absolute source offsets,
//! filesystem paths or arbitrary source metadata are put in the stream.
use std::io;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub struct Sample {
    pub offset: u64,
    pub dts: u64,
    pub size: u32,
    pub duration: u32,
    pub cts: i32,
    pub sync: bool,
}

pub struct Track<'a> {
    pub entry: &'a [u8],
    pub scale: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Default)]
struct Boxes(Vec<u8>);

impl Boxes {
    fn word(&mut self, v: u32) {
        self.0.extend(v.to_be_bytes());
    }
    fn words(&mut self, values: &[u32]) {
        for &value in values {
            self.word(value);
        }
    }
    // Both the descriptor (<=256 KiB) and media runs (<=24 MiB each)
    // are bounded before serialization, so every box uses a 32-bit size.
    fn atom(&mut self, name: &[u8; 4], write: impl FnOnce(&mut Self)) {
        let pos = self.0.len();
        self.word(0);
        self.0.extend(name);
        write(self);
        let len = (self.0.len() - pos) as u32;
        self.0[pos..pos + 4].copy_from_slice(&len.to_be_bytes());
    }
    fn matrix(&mut self) {
        self.words(&[65536, 0, 0, 0, 65536, 0, 0, 0, 1 << 30]);
    }

    fn track(&mut self, id: u32, t: &Track<'_>) {
        let video = id == 1;
        self.atom(b"trak", |b| {
            b.atom(b"tkhd", |b| {
                b.words(&[
                    7,
                    0,
                    0,
                    id,
                    0,
                    0,
                    0,
                    0,
                    0,
                    if video { 0 } else { 0x0100_0000 },
                ]);
                b.matrix();
                b.words(&[t.width, t.height]);
            });
            b.atom(b"mdia", |b| {
                b.atom(b"mdhd", |b| b.words(&[0, 0, 0, t.scale, 0, 0x55c4_0000]));
                b.atom(b"hdlr", |b| {
                    b.words(&[0, 0]);
                    b.0.extend(if video { b"vide" } else { b"soun" });
                    b.words(&[0, 0, 0]);
                    b.0.push(0);
                });
                b.atom(b"minf", |b| {
                    if video {
                        b.atom(b"vmhd", |b| b.words(&[1, 0, 0]));
                    } else {
                        b.atom(b"smhd", |b| b.words(&[0, 0]));
                    }
                    b.atom(b"dinf", |b| {
                        b.atom(b"dref", |b| {
                            b.words(&[0, 1]);
                            b.atom(b"url ", |b| b.word(1));
                        })
                    });
                    b.atom(b"stbl", |b| {
                        b.atom(b"stsd", |b| {
                            b.words(&[0, 1]);
                            b.0.extend(t.entry);
                        });
                        for name in [b"stts", b"stsc", b"stsz", b"stco"] {
                            b.atom(name, |b| {
                                b.words(&[0, 0]);
                                if name == b"stsz" {
                                    b.word(0)
                                }
                            });
                        }
                    });
                });
            });
        });
    }
}

pub fn init(video: &Track<'_>, audio: &Track<'_>) -> Vec<u8> {
    init_with_optional_audio(video, Some(audio))
}

/// A video-only movie must not advertise an empty sound track or its defaults.
pub fn init_with_optional_audio(video: &Track<'_>, audio: Option<&Track<'_>>) -> Vec<u8> {
    let mut b = Boxes::default();
    let tracks = if audio.is_some() { 2 } else { 1 };
    b.atom(b"ftyp", |b| b.0.extend(b"iso6\0\0\0\x01iso6mp41dash"));
    b.atom(b"moov", |b| {
        b.atom(b"mvhd", |b| {
            b.words(&[0, 0, 0, 1000, 0, 65536, 0x0100_0000, 0, 0]);
            b.matrix();
            b.words(&[0, 0, 0, 0, 0, 0, tracks + 1]);
        });
        b.track(1, video);
        if let Some(audio) = audio {
            b.track(2, audio);
        }
        b.atom(b"mvex", |b| {
            for id in 1..=tracks {
                b.atom(b"trex", |b| b.words(&[0, id, 1, 0, 0, 0]));
            }
        });
    });
    b.0
}

pub fn audio_entry(rate: u32, channels: u16, esds: &[u8]) -> io::Result<Vec<u8>> {
    if !(8000..=65535).contains(&rate) || !(1..=8).contains(&channels) || esds.len() > 65_536 {
        return Err(invalid("invalid audio description"));
    }
    let mut b = Boxes::default();
    b.atom(b"mp4a", |b| {
        b.words(&[0, 1, 0, 0, (u32::from(channels) << 16) | 16, 0, rate << 16]);
        b.atom(b"esds", |b| b.0.extend(esds));
    });
    Ok(b.0)
}

pub fn aac_entry(rate: u32, channels: u16, asc: &[u8]) -> io::Result<Vec<u8>> {
    if !(2..=64).contains(&asc.len()) {
        return Err(invalid("invalid AAC config"));
    }
    let n = asc.len() as u8;
    // ES_Descriptor with MPEG-4 Audio DecoderConfig, AudioSpecificConfig and SLConfig.
    let mut esds = vec![0, 0, 0, 0, 3, 23 + n, 0, 2, 0, 4, 15 + n, 0x40, 0x15];
    esds.extend([0; 11]);
    esds.extend([5, n]);
    esds.extend(asc);
    esds.extend([6, 1, 2]);
    audio_entry(rate, channels, &esds)
}

pub fn visual_entry(
    width: u16,
    height: u16,
    codec: containr::mp4::VisualCodec,
    config: &[u8],
) -> io::Result<Vec<u8>> {
    use containr::mp4::VisualCodec;
    let (name, record) = match codec {
        VisualCodec::Avc => (b"avc1", b"avcC"),
        VisualCodec::Hevc => (b"hvc1", b"hvcC"),
        VisualCodec::Av1 => (b"av01", b"av1C"),
    };
    if width == 0 || height == 0 || config.len() > 65_536 || config.is_empty() {
        return Err(invalid("invalid video description"));
    }
    let mut b = Boxes::default();
    b.atom(name, |b| {
        b.words(&[
            0,
            1,
            0,
            0,
            0,
            0,
            (u32::from(width) << 16) | u32::from(height),
            0x0048_0000,
            0x0048_0000,
            0,
        ]);
        b.0.extend(1u16.to_be_bytes());
        b.0.extend([0; 32]);
        b.word(0x0018_ffff);
        b.atom(record, |b| b.0.extend(config));
    });
    Ok(b.0)
}

pub fn fragment(seq: u32, video: &[Sample], audio: &[Sample], data: Vec<u8>) -> Vec<u8> {
    let mut b = Boxes::default();
    let mut offsets = Vec::new();
    let mut preceding = 0usize;
    b.atom(b"moof", |b| {
        b.atom(b"mfhd", |b| b.words(&[0, seq]));
        for (id, samples) in [(1, video), (2, audio)] {
            if samples.is_empty() {
                continue;
            }
            b.atom(b"traf", |b| {
                b.atom(b"tfhd", |b| b.words(&[0x0002_0000, id]));
                b.atom(b"tfdt", |b| {
                    b.word(1 << 24);
                    b.0.extend(samples[0].dts.to_be_bytes());
                });
                b.atom(b"trun", |b| {
                    // Version 1 permits negative composition offsets for reordered frames.
                    b.words(&[0x0100_0f01, samples.len() as u32]);
                    offsets.push((b.0.len(), preceding));
                    b.word(0);
                    for s in samples {
                        b.words(&[
                            s.duration,
                            s.size,
                            if s.sync { 0x0200_0000 } else { 0x0101_0000 },
                            s.cts as u32,
                        ]);
                        preceding += s.size as usize;
                    }
                });
            });
        }
    });
    debug_assert_eq!(preceding, data.len());
    for (pos, start) in offsets {
        let offset = (b.0.len() + 8 + start) as u32;
        b.0[pos..pos + 4].copy_from_slice(&offset.to_be_bytes());
    }
    b.atom(b"mdat", |b| b.0.extend(data));
    b.0
}
