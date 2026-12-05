//! The worker's one content digest (`media/subtitles/store.py`, `digest`).
//!
//! Every key the worker keeps on disk is this: SHA-256 over the parts joined
//! by U+001F, the first 32 hexadecimal characters. Keys already on the
//! appliance were made this way, so it must not change by one byte.

use sha2::{Digest, Sha256};

/// `sha256("\x1f".join(parts)).hexdigest()[:32]`.
pub fn digest(parts: &[&str]) -> String {
    let hash = Sha256::digest(parts.join("\u{1f}").as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in hash {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex.truncate(32);
    hex
}

/// A key as the store writes them: `^[0-9a-f]{32}$`.
pub fn valid_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values from coreutils, not from this module:
    //   printf 'subtitle\x1fhello' | sha256sum | cut -c1-32
    //   printf ''                  | sha256sum | cut -c1-32
    //   printf 'job\x1fs1\x1fk'     | sha256sum | cut -c1-32
    #[test]
    fn digests_match_an_independent_sha256() {
        assert_eq!(
            digest(&["subtitle", "hello"]),
            include_str!("../tests/data/digest-subtitle-hello.txt").trim()
        );
        assert_eq!(digest(&[]), "e3b0c44298fc1c149afbf4c8996fb924");
        assert_eq!(
            digest(&["job", "s1", "k"]),
            include_str!("../tests/data/digest-job-s1-k.txt").trim()
        );
        assert_eq!(digest(&["ş"]).len(), 32);
    }

    #[test]
    fn keys_are_32_lowercase_hex() {
        assert!(valid_key("0123456789abcdef0123456789abcdef"));
        assert!(!valid_key("0123456789ABCDEF0123456789abcdef"));
        assert!(!valid_key("0123456789abcdef0123456789abcde"));
        assert!(!valid_key("../../etc/passwd"));
    }
}
