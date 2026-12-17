//! A seekable view over verified, parent-named volumes. No joined payload
//! is written. Reads stop at each recorded length, including after a seek.
use crate::{open_input, MAX_BYTES};
use anyhow::{ensure, Result};
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

trait Input: Read + Seek {}
impl<T: Read + Seek> Input for T {}

pub(super) struct Parts {
    inputs: Vec<Box<dyn Input>>,
    ends: Vec<u64>,
    current: usize,
    position: u64,
}

impl Parts {
    pub fn open(
        dir: &Path,
        first: File,
        bytes: u64,
        request: Option<(u64, usize)>,
        name: fn(u64, usize) -> String,
    ) -> Result<Self> {
        let mut view = Self {
            inputs: vec![Box::new(first)],
            ends: vec![bytes],
            current: 0,
            position: 0,
        };
        if let Some((seed, count)) = request {
            for index in 2..=count {
                let (file, len) = open_input(dir, &name(seed, index))?;
                let end = view.len() + len;
                ensure!(end <= MAX_BYTES, "excessive multipart archive input");
                view.inputs.push(Box::new(file));
                view.ends.push(end);
            }
        }
        Ok(view)
    }

    pub fn ends(&self) -> &[u64] {
        &self.ends
    }

    pub fn len(&self) -> u64 {
        *self.ends.last().unwrap()
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn jump(&mut self, offset: u64) -> Result<()> {
        ensure!(offset < self.len(), "offset outside volume set");
        self.seek(SeekFrom::Start(offset))?;
        Ok(())
    }

    // Only the ZIP index is translated to absolute offsets. Keep the same
    // open handles and every payload byte below the directory unchanged.
    pub fn replace_index(&mut self, start: u64, index: Vec<u8>) -> io::Result<()> {
        if start == 0 || start >= self.len() || index.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let last = self.ends.partition_point(|&end| end < start);
        self.ends.truncate(last + 1);
        self.inputs.truncate(last + 1);
        self.ends[last] = start;
        self.ends.push(start + index.len() as u64);
        self.inputs.push(Box::new(Cursor::new(index)));
        self.rewind()
    }
}

impl Seek for Parts {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let pos = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len().checked_add_signed(delta),
        }
        .filter(|&pos| pos <= self.len())
        .ok_or(io::ErrorKind::InvalidInput)?;
        let i = self.ends.partition_point(|&end| end <= pos);
        if let Some(file) = self.inputs.get_mut(i) {
            let start = if i == 0 { 0 } else { self.ends[i - 1] };
            file.seek(SeekFrom::Start(pos - start))?;
        }
        self.current = i;
        self.position = pos;
        Ok(pos)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position)
    }
}

impl Read for Parts {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.position == self.len() {
            return Ok(0);
        }
        if self.position == self.ends[self.current] {
            self.inputs[self.current + 1].rewind()?;
            self.current += 1;
        }
        let left = self.ends[self.current] - self.position;
        let len = left.min(buf.len() as u64) as usize;
        let n = self.inputs[self.current].read(&mut buf[..len])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.position += n as u64;
        Ok(n)
    }
}
