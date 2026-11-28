use std::fs::File;
use std::io::Read;
use std::path::Path;

use md5::Md5;
use sha2::{Digest, Sha256};

use crate::error::CoreError;
use crate::types::{ChecksumAlgo, ChecksumSpec};

const BUFFER_SIZE: usize = 65_536;

/// Verifies `path` against `spec` using a fixed 64 KiB streaming buffer.
pub fn verify_file(path: &Path, spec: &ChecksumSpec) -> Result<String, CoreError> {
    let mut file = File::open(path)?;
    let mut buf = [0u8; BUFFER_SIZE];

    let actual = match spec.algo {
        ChecksumAlgo::Sha256 => {
            let mut hasher = Sha256::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            hex_lower(&hasher.finalize())
        }
        ChecksumAlgo::Blake3 => {
            let mut hasher = blake3::Hasher::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            hasher.finalize().to_hex().to_string()
        }
        ChecksumAlgo::Md5 => {
            let mut hasher = Md5::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            hex_lower(&hasher.finalize())
        }
    };

    if actual != spec.expected {
        return Err(CoreError::ChecksumMismatch {
            expected: spec.expected.clone(),
            actual,
        });
    }

    Ok(actual)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn verifies_sha256_blake3_and_md5() {
        let mut tmp = NamedTempFile::new().unwrap();
        tmp.write_all(b"rustydm-checksum-test").unwrap();
        tmp.flush().unwrap();

        let expected_sha256 = hex_lower(&Sha256::digest(b"rustydm-checksum-test"));
        let expected_blake3 = blake3::hash(b"rustydm-checksum-test").to_hex().to_string();
        let expected_md5 = hex_lower(&Md5::digest(b"rustydm-checksum-test"));

        assert!(verify_file(
            tmp.path(),
            &ChecksumSpec {
                algo: ChecksumAlgo::Sha256,
                expected: expected_sha256,
            }
        )
        .is_ok());

        assert!(verify_file(
            tmp.path(),
            &ChecksumSpec {
                algo: ChecksumAlgo::Blake3,
                expected: expected_blake3,
            }
        )
        .is_ok());

        assert!(verify_file(
            tmp.path(),
            &ChecksumSpec {
                algo: ChecksumAlgo::Md5,
                expected: expected_md5,
            }
        )
        .is_ok());

        assert!(matches!(
            verify_file(
                tmp.path(),
                &ChecksumSpec {
                    algo: ChecksumAlgo::Sha256,
                    expected: "0000".to_string(),
                }
            ),
            Err(CoreError::ChecksumMismatch { .. })
        ));
    }
}
