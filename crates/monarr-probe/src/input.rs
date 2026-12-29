//! Indexed, descriptor-only access to recorded A/V streams.
use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
};

use anyhow::{ensure, Result};
use containr::{mkv, mp4, Packet, Track};

/// File::try_clone shares a cursor. Video and audio use independent logical
/// offsets even when they originate from the same authorized descriptor.
pub(crate) struct Positioned {
    file: File,
    offset: u64,
}
/// Return an independent cursor over an authorized, possibly cloned file.
pub fn positioned_reader(file: File) -> impl Read + Seek + Send {
    Positioned { file, offset: 0 }
}

impl Read for Positioned {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(&self.file, buf, self.offset)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(&self.file, buf, self.offset)?;
        #[cfg(not(any(unix, windows)))]
        let n = {
            self.file.seek(SeekFrom::Start(self.offset))?;
            self.file.read(buf)?
        };
        self.offset = self
            .offset
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::other("input offset overflow"))?;
        Ok(n)
    }
}

impl Seek for Positioned {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.offset = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.offset.checked_add_signed(n),
            SeekFrom::End(n) => self.file.metadata()?.len().checked_add_signed(n),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid input offset"))?;
        Ok(self.offset)
    }
}

type Reader = BufReader<Positioned>;
pub(crate) type Packets = Box<dyn Iterator<Item = containr::Result<Packet>> + Send>;

pub(crate) enum Input {
    Mp4(mp4::Demuxer<Reader>),
    Mkv(mkv::Demuxer<Reader>),
}

impl Input {
    pub(crate) fn open(file: File) -> Result<Self> {
        ensure!(
            file.metadata()?.is_file(),
            "media input is not a regular file"
        );
        let mut file = Positioned { file, offset: 0 };
        let mut magic = [0; 4];
        file.read_exact(&mut magic)?;
        file.rewind()?;
        let reader = BufReader::with_capacity(128 * 1024, file);
        let input = if magic == [0x1a, 0x45, 0xdf, 0xa3] {
            Self::Mkv(mkv::Demuxer::open(reader)?)
        } else {
            Self::Mp4(mp4::Demuxer::open(reader)?)
        };
        ensure!(
            !matches!(&input, Self::Mkv(src) if src.truncated()),
            "truncated Matroska input"
        );
        let tracks = input.tracks();
        ensure!(
            !tracks.is_empty() && tracks.len() <= 64,
            "invalid track count"
        );
        ensure!(
            tracks.iter().all(|t| t.timebase.num != 0
                && t.timebase.den != 0
                && t.sample_count <= 4_000_000
                && t.sample_entries.len() <= 1
                && t.matroska.as_ref().is_none_or(|m| m.content_decoded)),
            "unsupported or encrypted track"
        );
        Ok(input)
    }

    pub(crate) fn tracks(&self) -> &[Track] {
        match self {
            Self::Mp4(src) => src.tracks(),
            Self::Mkv(src) => src.tracks(),
        }
    }

    pub(crate) fn packets(&self, id: u32) -> Result<Packets> {
        Ok(match self {
            Self::Mp4(src) => Box::new(src.track_packets(id)?),
            Self::Mkv(src) => Box::new(src.track_packets(id)?),
        })
    }

    pub(crate) fn read(&mut self, p: &Packet) -> Result<Vec<u8>> {
        ensure!(
            p.description_index == 1 && p.size <= 32 * 1024 * 1024,
            "unsupported media packet"
        );
        let bytes = match self {
            Self::Mp4(src) => src.read_packet(p)?,
            Self::Mkv(src) => src.read_packet(p)?,
        };
        ensure!(bytes.len() <= 32 * 1024 * 1024, "oversized media packet");
        Ok(bytes)
    }
}
