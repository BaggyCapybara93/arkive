use std::io::{self, Cursor, Seek, SeekFrom, Write};

/// ZIP patches each entry's CRC and sizes after writing its data. Keep recent
/// writes seekable so short entries can be patched without flushing to disk.
/// The caller supplies a new file at offset zero and must flush before publishing.
pub(super) struct ZipBuffer<W> {
    inner: W,
    start: u64,
    pending: Cursor<Vec<u8>>,
}

impl<W: Write + Seek> ZipBuffer<W> {
    pub(super) fn new(inner: W, capacity: usize) -> Self {
        Self {
            inner,
            start: 0,
            pending: Cursor::new(Vec::with_capacity(capacity)),
        }
    }

    fn drain(&mut self) -> io::Result<()> {
        let bytes = self.pending.get_ref();
        if bytes.is_empty() {
            return Ok(());
        }
        self.inner.write_all(bytes)?;
        let position = self.start + self.pending.position();
        // A flush during a header patch must preserve the logical cursor.
        if self.pending.position() != bytes.len() as u64 {
            self.inner.seek(SeekFrom::Start(position))?;
        }
        self.start = position;
        self.pending.get_mut().clear();
        self.pending.set_position(0);
        Ok(())
    }
}

impl<W: Write + Seek> Write for ZipBuffer<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let capacity = self.pending.get_ref().capacity();
        if bytes.len() > capacity - self.pending.position() as usize {
            self.drain()?;
        }
        if bytes.len() >= capacity {
            let written = self.inner.write(bytes)?;
            self.start += written as u64;
            return Ok(written);
        }
        self.pending.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.drain()?;
        self.inner.flush()
    }
}

impl<W: Write + Seek> Seek for ZipBuffer<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            SeekFrom::Current(0) => return Ok(self.start + self.pending.position()),
            SeekFrom::Start(offset)
                if offset >= self.start
                    && offset - self.start <= self.pending.get_ref().len() as u64 =>
            {
                self.pending.set_position(offset - self.start);
                return Ok(offset);
            }
            _ => {}
        }
        self.drain()?;
        self.start = self.inner.seek(pos)?;
        Ok(self.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    fn patches_preserve_position_across_flushes_and_buffer_boundaries() {
        let mut output = ZipBuffer::new(Cursor::new(Vec::new()), 8);
        output.write_all(b"abcdefgh").unwrap();
        output.write_all(b"ijklmn").unwrap();
        output.seek(SeekFrom::Start(9)).unwrap();
        output.write_all(b"X").unwrap();
        assert_eq!(output.stream_position().unwrap(), 10);
        output.flush().unwrap();
        output.write_all(b"Y").unwrap();
        output.seek(SeekFrom::Start(1)).unwrap();
        output.write_all(b"Z").unwrap();
        assert_eq!(output.seek(SeekFrom::End(0)).unwrap(), 14);
        assert_eq!(output.inner.into_inner(), b"aZcdefghiXYlmn");
    }

    #[test]
    fn short_final_write_is_reported() {
        let mut output = ZipBuffer::new(Cursor::new([0u8; 2]), 8);
        output.write_all(b"abcd").unwrap();
        assert_eq!(output.flush().unwrap_err().kind(), io::ErrorKind::WriteZero);
    }

    #[test]
    fn zip_and_zip64_headers_match_unbuffered_output() {
        fn archive<W: Write + Seek>(writer: W) -> W {
            let mut zip = zip::ZipWriter::new(writer);
            for (i, size) in [0, 1, 32, 511, 512, 513, 1024].into_iter().enumerate() {
                let options = SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored)
                    .large_file(i % 2 == 0);
                zip.start_file(i.to_string(), options).unwrap();
                zip.write_all(&vec![i as u8; size]).unwrap();
            }
            zip.finish().unwrap()
        }
        let expected = archive(Cursor::new(Vec::new())).into_inner();
        for capacity in [16, 512, 8192] {
            let mut output = archive(ZipBuffer::new(Cursor::new(Vec::new()), capacity));
            output.flush().unwrap();
            assert_eq!(output.inner.into_inner(), expected);
        }
    }
}
