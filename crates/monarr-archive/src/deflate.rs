//! Raw Deflate shared by ZIP members and 7z folders.
use anyhow::{ensure, Result};
use std::io::{self, BufRead, BufReader, Read};

pub(super) fn decode(
    raw: impl Read,
    packed: u64,
    unpack: impl FnOnce(&mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut stream = Deflate {
        input: BufReader::new(raw.take(packed)),
        decoder: flate2::Decompress::new(false),
        finished: false,
    };
    unpack(&mut stream)?;
    ensure!(
        stream.read(&mut [0])? == 0 && stream.finished && stream.decoder.total_in() == packed,
        "incorrect Deflate stream boundary"
    );
    Ok(())
}

// A decoder that treats EOF as success could accept a truncated end marker
// even with a correct output CRC. Require both StreamEnd and exact input use.
struct Deflate<R> {
    input: R,
    decoder: flate2::Decompress,
    finished: bool,
}

impl<R: BufRead> Read for Deflate<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !buf.is_empty() && !self.finished {
            let before_in = self.decoder.total_in();
            let before_out = self.decoder.total_out();
            let status = self.decoder.decompress(
                self.input.fill_buf()?,
                buf,
                flate2::FlushDecompress::None,
            )?;
            let consumed = (self.decoder.total_in() - before_in) as usize;
            self.input.consume(consumed);
            self.finished = status == flate2::Status::StreamEnd;
            let produced = (self.decoder.total_out() - before_out) as usize;
            if produced != 0 || self.finished {
                return Ok(produced);
            }
            if consumed == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(0)
    }
}
