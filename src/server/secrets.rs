//! Encryption for values stored in the database (service variables).
//!
//! The key lives in its own file in the data folder, not in the database, so
//! a copy of the database alone (a backup, a leaked file) does not reveal the
//! values. Each value is sealed with XChaCha20-Poly1305 under a fresh random
//! nonce, and bound to the row it belongs to, so a sealed value moved to
//! another row does not open.

use chacha20poly1305::{
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload},
    XChaCha20Poly1305, XNonce,
};
use std::path::Path;

const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;

pub struct Cipher(XChaCha20Poly1305);

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

impl Cipher {
    pub fn from_key(key: &[u8]) -> Result<Self, String> {
        XChaCha20Poly1305::new_from_slice(key)
            .map(Cipher)
            .map_err(|_| format!("the encryption key must be {KEY_LEN} bytes"))
    }

    /// Read the key file, creating it with a new random key on first use.
    pub fn load_or_create(path: &Path) -> Result<Self, String> {
        let key = match std::fs::read_to_string(path) {
            Ok(text) => from_hex(text.trim())
                .filter(|k| k.len() == KEY_LEN)
                .ok_or_else(|| format!("the key file {} is damaged", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = XChaCha20Poly1305::generate_key(&mut OsRng).to_vec();
                super::write_private(path, &to_hex(&key))
                    .map_err(|e| format!("cannot write the key file {}: {e}", path.display()))?;
                key
            }
            Err(e) => return Err(format!("cannot read the key file {}: {e}", path.display())),
        };
        Self::from_key(&key)
    }

    /// Encrypt `plain`. `context` names the row the value belongs to.
    pub fn seal(&self, context: &str, plain: &str) -> String {
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let sealed = self
            .0
            .encrypt(
                &nonce,
                Payload {
                    msg: plain.as_bytes(),
                    aad: context.as_bytes(),
                },
            )
            .expect("encrypting in memory cannot fail");
        format!("{}{}", to_hex(&nonce), to_hex(&sealed))
    }

    /// Decrypt a value made by `seal` with the same key and context.
    pub fn open(&self, context: &str, stored: &str) -> Result<String, String> {
        const BAD: &str =
            "a stored value could not be decrypted (wrong key file, or the data was altered)";
        let bytes = from_hex(stored)
            .filter(|b| b.len() > NONCE_LEN)
            .ok_or(BAD)?;
        let (nonce, sealed) = bytes.split_at(NONCE_LEN);
        let plain = self
            .0
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: sealed,
                    aad: context.as_bytes(),
                },
            )
            .map_err(|_| BAD)?;
        String::from_utf8(plain).map_err(|_| BAD.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cipher(byte: u8) -> Cipher {
        Cipher::from_key(&[byte; KEY_LEN]).unwrap()
    }

    #[test]
    fn round_trip() {
        let c = cipher(1);
        for plain in ["", "x", "postgres://u:p@db/app", "multi\nline\u{1F512}"] {
            let sealed = c.seal("svc/env/KEY", plain);
            assert!(!plain.is_empty() && !sealed.contains(plain) || plain.is_empty());
            assert_eq!(c.open("svc/env/KEY", &sealed).unwrap(), plain);
        }
    }

    #[test]
    fn the_same_value_never_seals_the_same_way_twice() {
        let c = cipher(1);
        assert_ne!(c.seal("ctx", "secret"), c.seal("ctx", "secret"));
    }

    #[test]
    fn wrong_key_context_or_altered_data_does_not_open() {
        let c = cipher(1);
        let sealed = c.seal("svc-a/env/KEY", "secret");
        assert!(
            cipher(2).open("svc-a/env/KEY", &sealed).is_err(),
            "another key"
        );
        assert!(
            c.open("svc-b/env/KEY", &sealed).is_err(),
            "moved to another row"
        );
        let mut flipped = sealed.clone().into_bytes();
        let last = flipped.len() - 1;
        flipped[last] = if flipped[last] == b'0' { b'1' } else { b'0' };
        assert!(
            c.open("svc-a/env/KEY", &String::from_utf8(flipped).unwrap())
                .is_err(),
            "one changed digit"
        );
        for junk in [
            "",
            "zz",
            "abc",
            "00",
            &"0".repeat(NONCE_LEN * 2),
            "secret",
            "é",
        ] {
            assert!(c.open("svc-a/env/KEY", junk).is_err(), "{junk:?}");
        }
    }

    #[test]
    fn sealed_bytes_that_are_not_text_are_refused() {
        // Seal raw non-UTF-8 bytes by hand; `open` must report an error, not panic.
        let c = cipher(1);
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let sealed =
            c.0.encrypt(
                &nonce,
                Payload {
                    msg: &[0xff, 0xfe],
                    aad: b"ctx",
                },
            )
            .unwrap();
        let stored = format!("{}{}", to_hex(&nonce), to_hex(&sealed));
        assert!(c.open("ctx", &stored).is_err());
    }

    #[test]
    fn key_file_is_created_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.key");
        let first = Cipher::load_or_create(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.len(), KEY_LEN * 2);
        let sealed = first.seal("ctx", "v");
        let again = Cipher::load_or_create(&path).unwrap();
        assert_eq!(again.open("ctx", &sealed).unwrap(), "v");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            text,
            "the key must not be regenerated"
        );
    }

    #[test]
    fn damaged_or_unreadable_key_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.key");
        for bad in [
            "",
            "not hex",
            "abcd",
            &"zz".repeat(KEY_LEN),
            &"ab".repeat(KEY_LEN + 1),
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(Cipher::load_or_create(&path).is_err(), "{bad:?}");
        }
        // A folder where the file should be cannot be read as a key.
        assert!(Cipher::load_or_create(dir.path()).is_err());
        // A key file whose folder does not exist cannot be created.
        assert!(Cipher::load_or_create(&dir.path().join("missing").join("k")).is_err());
        assert!(Cipher::from_key(&[0; 5]).is_err());
    }
}
