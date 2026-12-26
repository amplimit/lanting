//! Signatures of Lanting's official releases (issue #520): each file of a
//! release that `lanting pack install` takes has a minisign signature
//! beside it, `<file>.minisig`, verified with one of the public keys this
//! Lanting ships before the file is used.
//!
//! A checksum shows that a download is whole; a signature shows that the
//! file is the one the holder of the key signed.

use anyhow::{Context as _, bail};
use base64::Engine as _;

/// The minisign public keys that sign Lanting's official releases, each as
/// the second line of its `minisign.pub`: the release key, of id
/// `5BCACC88FF8F6BBB`. An official release that does not verify with one of
/// them is refused, `--unsigned-ok` or not.
pub const TRUSTED_KEYS: &[&str] = &["RWS7a4//iMzKWzKTcFT0tsbU95UnmhjCdfdRahu5Yd/H3VOZJ1et6yEG"];

/// What a file's signature showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// Signed with the trusted key of this id: 16 hex digits, as minisign
    /// shows a key's id.
    Verified { key_id: String },
    /// Not shown to be anyone's, and why.
    Unverified(String),
}

/// The id of a minisign key, from the bytes that hold it (a key's or a
/// signature's third to tenth): as minisign shows it.
fn key_id(bytes: &[u8]) -> Option<String> {
    let id: [u8; 8] = bytes.get(2..10)?.try_into().ok()?;
    Some(format!("{:016X}", u64::from_le_bytes(id)))
}

/// The id of the key that made `signature`, the text of a `.minisig`.
fn signer(signature: &str) -> Option<String> {
    let line = signature.lines().nth(1)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(line.trim())
        .ok()?;
    key_id(&bytes)
}

/// The id of public key `key`, as [`TRUSTED_KEYS`] holds one.
#[cfg(test)]
fn id_of(key: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(key.trim())
        .ok()?;
    key_id(&bytes)
}

/// What `signature` (the text of `<file>.minisig`, when there is one) shows
/// of `file`, checked with the public keys `keys`. A signature made with one
/// of them that does not verify is an error: the file is not the one that
/// was signed, and is not to be installed however it is asked for.
pub fn check(file: &[u8], signature: Option<&str>, keys: &[&str]) -> anyhow::Result<Checked> {
    let Some(text) = signature else {
        return Ok(Checked::Unverified("it has no signature (.minisig)".into()));
    };
    let decoded = minisign_verify::Signature::decode(text)
        .map_err(|e| anyhow::anyhow!("its signature (.minisig) cannot be read: {e}"))?;
    let signer = signer(text).context("its signature (.minisig) names no key")?;
    for key in keys {
        let public = minisign_verify::PublicKey::from_base64(key.trim())
            .map_err(|e| anyhow::anyhow!("a key Lanting trusts cannot be read: {e}"))?;
        match public.verify(file, &decoded, false) {
            Ok(()) => return Ok(Checked::Verified { key_id: signer }),
            Err(minisign_verify::Error::UnexpectedKeyId) => {}
            Err(e) => bail!(
                "its signature, by key {signer}, which Lanting trusts, does not verify ({e}): it \
                 is not the file that was signed; refusing it"
            ),
        }
    }
    Ok(Checked::Unverified(if keys.is_empty() {
        format!(
            "it is signed by key {signer}, but this Lanting has no release key yet, so no \
             signature verifies"
        )
    } else {
        format!("it is signed by key {signer}, which is not one Lanting trusts")
    }))
}

/// The public key of a key pair made for the tests only, which signed
/// `tests/fixtures/packs/lanting-pack-demo-0.1.0.tar.gz`; its secret key
/// was not kept. A fixture changed is signed with a key pair made anew
/// (`minisign -G`), whose public key and id go here.
#[cfg(test)]
pub const TEST_KEY: &str = "RWQTFcHFKdAJ3n/8p+gtAtXu/762PFq6chWbpOe2cz3RYImEfcgVGTvi";

/// [`TEST_KEY`]'s id.
#[cfg(test)]
pub const TEST_KEY_ID: &str = "DE09D029C5C11513";

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    const ARCHIVE: &[u8] = include_bytes!("../tests/fixtures/packs/lanting-pack-demo-0.1.0.tar.gz");
    const SIGNATURE: &str =
        include_str!("../tests/fixtures/packs/lanting-pack-demo-0.1.0.tar.gz.minisig");

    fn test_key() -> &'static str {
        TEST_KEY
    }

    #[test]
    fn the_trusted_keys_are_minisign_public_keys() {
        for key in TRUSTED_KEYS {
            assert!(
                minisign_verify::PublicKey::from_base64(key).is_ok(),
                "{key}"
            );
            assert!(id_of(key).is_some(), "{key}");
        }
        let ids: Vec<Option<String>> = TRUSTED_KEYS.iter().map(|key| id_of(key)).collect();
        assert_eq!(ids, [Some("5BCACC88FF8F6BBB".to_string())]);
        assert_eq!(id_of(test_key()).as_deref(), Some(TEST_KEY_ID));
    }

    #[test]
    fn a_file_signed_with_a_trusted_key_is_verified() {
        let checked = check(ARCHIVE, Some(SIGNATURE), &[test_key()]).unwrap();
        assert_eq!(
            checked,
            Checked::Verified {
                key_id: TEST_KEY_ID.to_string()
            }
        );
    }

    #[test]
    fn a_file_that_is_not_the_one_signed_is_refused() {
        let mut changed = ARCHIVE.to_vec();
        changed.push(0);
        let err = check(&changed, Some(SIGNATURE), &[test_key()]).unwrap_err();
        assert!(err.to_string().contains("does not verify"), "{err}");
        let err = check(
            ARCHIVE,
            Some("untrusted comment: x\nnot base64\n"),
            &[test_key()],
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot be read"), "{err}");
    }

    #[test]
    fn a_file_without_a_trusted_signature_is_unverified_and_says_why() {
        let Checked::Unverified(why) = check(ARCHIVE, None, &[test_key()]).unwrap() else {
            panic!("verified without a signature");
        };
        assert!(why.contains("no signature"), "{why}");
        let Checked::Unverified(why) = check(ARCHIVE, Some(SIGNATURE), &[]).unwrap() else {
            panic!("verified with no key");
        };
        assert!(
            why.contains("no release key yet") && why.contains(TEST_KEY_ID),
            "{why}"
        );
        // A key pair of minisign's own documentation stands for another.
        let other = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        let Checked::Unverified(why) = check(ARCHIVE, Some(SIGNATURE), &[other]).unwrap() else {
            panic!("verified with another key");
        };
        assert!(why.contains("not one Lanting trusts"), "{why}");
        assert_eq!(
            check(ARCHIVE, Some(SIGNATURE), &[other, test_key()]).unwrap(),
            Checked::Verified {
                key_id: TEST_KEY_ID.to_string()
            }
        );
    }
}
