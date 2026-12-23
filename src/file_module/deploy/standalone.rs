use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use super::{
    CompressionMethod, FileManagerError, FrameDecoder, MAX_ARCHIVE_FILE_BYTES,
    MAX_XZ_DECODER_MEMORY_BYTES, XzDecoder, XzStream, create_temp_file_sibling, publish_staged,
};
use crate::file_validation::handlers::ensure_not_nested;

pub(super) fn restore(
    input: &Path,
    target: &Path,
    method: CompressionMethod,
    force: bool,
) -> Result<(), FileManagerError> {
    if !fs::symlink_metadata(input)?.is_file() || target.is_dir() {
        return Err(FileManagerError::InvalidInput(
            "Standalone decompression requires a regular file and a file destination".into(),
        ));
    }
    ensure_not_nested(input, target)?;
    let staged = create_temp_file_sibling(target)?;
    let result = (|| {
        let mut output = File::create(&staged)?;
        decode(
            File::open(input)?,
            method,
            &mut output,
            MAX_ARCHIVE_FILE_BYTES,
        )?;
        output.sync_all()?;
        drop(output);
        publish_staged(&staged, target, force)
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

fn decode(
    input: impl Read,
    method: CompressionMethod,
    output: &mut impl Write,
    mut remaining: u64,
) -> Result<(), FileManagerError> {
    let mut input = BufReader::new(input);
    if input.fill_buf()?.is_empty() {
        return Err(FileManagerError::InvalidInput(
            "Empty compressed stream".into(),
        ));
    }
    let mut unpack = |reader: &mut dyn Read| -> Result<(), FileManagerError> {
        let size = io::copy(&mut reader.take(remaining + 1), output)?;
        remaining = remaining.checked_sub(size).ok_or_else(|| {
            FileManagerError::InvalidInput("Standalone file exceeds the expanded-size limit".into())
        })?;
        Ok(())
    };
    match method {
        CompressionMethod::Gzip => unpack(&mut flate2::bufread::MultiGzDecoder::new(input)),
        CompressionMethod::Bzip2 => unpack(&mut bzip2::bufread::MultiBzDecoder::new(input)),
        CompressionMethod::Xz => {
            let stream = XzStream::new_stream_decoder(
                MAX_XZ_DECODER_MEMORY_BYTES,
                xz2::stream::CONCATENATED,
            )
            .map_err(|e| {
                FileManagerError::InvalidInput(format!("Could not initialize XZ decoder: {e}"))
            })?;
            unpack(&mut XzDecoder::new_stream(input, stream))
        }
        CompressionMethod::Zstd => {
            let mut decoder = zstd::Decoder::with_buffer(input)?;
            decoder.window_log_max(28)?;
            unpack(&mut decoder)
        }
        CompressionMethod::Lz4 => {
            while !input.fill_buf()?.is_empty() {
                unpack(&mut FrameDecoder::new(FrameInput(&mut input)))?;
            }
            Ok(())
        }
    }
}

// lz4_flex treats EOF while reading a block header as the end of a frame.
// Only accept an actual end marker. The caller checks EOF between frames.
struct FrameInput<R>(R);

impl<R: Read> Read for FrameInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf)? {
            0 if !buf.is_empty() => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Truncated LZ4 frame",
            )),
            n => Ok(n),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_module::{
        FileManager,
        compress::{ArchiveFormat, CompressionPlan},
        deploy,
    };
    use crate::settings::Settings;
    use crate::test::TestDir;

    const CODECS: [(&str, CompressionMethod); 5] = [
        ("gz", CompressionMethod::Gzip),
        ("zst", CompressionMethod::Zstd),
        ("lz4", CompressionMethod::Lz4),
        ("xz", CompressionMethod::Xz),
        ("bz2", CompressionMethod::Bzip2),
    ];

    #[test]
    fn standalone_round_trip_metadata_and_concatenation() {
        let temp = TestDir::new("single-stream");
        let settings = Settings::default();
        let original = temp.path().join("original");
        let data: Vec<u8> = (0..131_073).map(|i| (i % 251) as u8).collect();
        for (suffix, codec) in CODECS {
            for input in [data.as_slice(), b""] {
                let folder = temp.path().join(format!("{suffix}-{}", input.len()));
                let backup = folder.join(format!("source.{suffix}"));
                fs::create_dir(&folder).unwrap();
                fs::write(&original, input).unwrap();
                let plan =
                    CompressionPlan::resolve(&backup, None, None, settings.compression_method)
                        .unwrap();
                assert_eq!(plan.format(), ArchiveFormat::Standalone);
                assert_eq!(plan.method(), Some(codec));
                FileManager::new(&original, &backup, &settings)
                    .compress_filtered(plan, false, None)
                    .unwrap();
                deploy::save_compressed_manifest_with_ignores(
                    &original,
                    &backup,
                    plan.method(),
                    plan.format(),
                    &[],
                )
                .unwrap();
                let target = folder.join("new-name");
                deploy::deploy(&backup, Some(&target), false, false, &settings).unwrap();
                assert_eq!(fs::read(&target).unwrap(), input);
                let bytes = fs::read(&backup).unwrap();
                fs::write(&backup, bytes.repeat(2)).unwrap();
                let target = folder.join("subdir/combined");
                deploy::extract(&backup, &target, &settings).unwrap();
                assert_eq!(fs::read(&target).unwrap(), input.repeat(2));
                assert!(deploy::extract(&backup, &target, &settings).is_err());
                assert_eq!(fs::read(&original).unwrap(), input);
            }
        }
    }

    #[test]
    fn standalone_rejects_truncation_and_bounds_combined_output() {
        let temp = TestDir::new("stream-limits");
        let original = temp.path().join("source");
        let target = temp.path().join("target");
        let settings = Settings::default();
        fs::write(&original, b"seven77").unwrap();
        for (suffix, codec) in CODECS {
            let backup = temp.path().join(format!("backup.{suffix}"));
            let plan = CompressionPlan::resolve(&backup, None, None, codec).unwrap();
            FileManager::new(&original, &backup, &settings)
                .compress_filtered(plan, false, None)
                .unwrap();
            let bytes = fs::read(&backup).unwrap();
            decode(bytes.as_slice(), codec, &mut io::sink(), 7).unwrap();
            assert!(decode(bytes.repeat(2).as_slice(), codec, &mut io::sink(), 13).is_err());
            assert!(decode(&[][..], codec, &mut io::sink(), 7).is_err());
            for trim in [1, 8] {
                fs::write(&backup, &bytes[..bytes.len() - trim]).unwrap();
                assert!(
                    deploy::extract(&backup, &target, &settings).is_err(),
                    "{suffix}, {trim}"
                );
                assert!(!target.exists());
                assert!(restore(&backup, &original, codec, true).is_err());
                assert_eq!(fs::read(&original).unwrap(), b"seven77");
            }
            fs::remove_file(&backup).unwrap();
            assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        }
    }
}
