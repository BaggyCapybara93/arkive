use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read};

const HASH_BUFFER_BYTES: usize = 128 * 1024;

pub fn hash_file(path: &str) -> std::io::Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = [0; HASH_BUFFER_BYTES];

    loop {
        let bytes_read = reader.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }

    let result = hasher.finalize();
    let mut hex = String::with_capacity(result.len() * 2);

    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in result {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }

    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::{HASH_BUFFER_BYTES, hash_file};
    use crate::test::TestDir;
    use sha2::Digest;

    #[test]
    fn hashes_empty_small_and_multibuffer_files() {
        let temp = TestDir::new("hash-buffer");
        let path = temp.path().join("data");
        std::fs::write(&path, b"").unwrap();
        assert_eq!(
            hash_file(path.to_str().unwrap()).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let bytes: Vec<u8> = (0..HASH_BUFFER_BYTES * 2 + 17)
            .map(|n| (n % 251) as u8)
            .collect();
        std::fs::write(&path, &bytes).unwrap();
        let expected = sha2::Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(hash_file(path.to_str().unwrap()).unwrap(), expected);
    }
}
