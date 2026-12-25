use crate::error::MsigError;
use crate::infra::signer::Signer;
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

pub struct KeypairSigner {
    pubkey: solana_pubkey::Pubkey,
    secret: Zeroizing<Vec<u8>>,
}

pub(super) fn read_key_file(path: &str) -> Result<Zeroizing<String>, MsigError> {
    let p = Path::new(path);
    if !p.exists() {
        return Err(MsigError::Signing(format!(
            "keypair file not found: {path}"
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = p
            .metadata()
            .map_err(|e| MsigError::Signing(format!("cannot stat keypair file {path}: {e}")))?
            .mode();
        if mode & 0o077 != 0 {
            return Err(MsigError::Signing(format!(
                "keypair file {path} has insecure permissions {:o}. Run: chmod 600 {path}",
                mode & 0o777
            )));
        }
    }

    Ok(Zeroizing::new(std::fs::read_to_string(p).map_err(|e| {
        MsigError::Signing(format!("failed to read keypair file {path}: {e}"))
    })?))
}

/// The wallet that `solana-keygen new` makes, and its recovery phrase.
#[cfg(feature = "vector")]
pub fn create_wallet(
    path: &str,
    save: super::Save,
) -> Result<(solana_pubkey::Pubkey, Zeroizing<String>), MsigError> {
    use rand_core::RngCore;

    let failed =
        |e: &dyn std::fmt::Display| MsigError::Signing(format!("failed to create {path}: {e}"));
    let mut entropy = Zeroizing::new([0; 16]); // 12 words
    rand_core::OsRng
        .try_fill_bytes(&mut *entropy)
        .map_err(|e| failed(&e))?;
    let mnemonic = bip39::Mnemonic::from_entropy(&*entropy).map_err(|e| failed(&e))?;
    let seed = Zeroizing::new(mnemonic.to_seed_normalized(""));
    let keypair = solana_keypair::keypair_from_seed(&*seed).map_err(|e| failed(&e))?;
    // The file `solana-keygen` writes: the 64 bytes as a JSON array.
    let bytes = Zeroizing::new(keypair.to_bytes());
    let mut contents = Zeroizing::new(Vec::with_capacity(512));
    serde_json::to_writer(&mut *contents, &bytes[..]).map_err(|e| failed(&e))?;
    super::save_key_file(path, &contents, save)?;
    let phrase = Zeroizing::new(mnemonic.to_string());
    Ok((KeypairSigner::from_file(path)?.pubkey(), phrase))
}

impl KeypairSigner {
    pub fn from_file(path: &str) -> Result<Self, MsigError> {
        Self::from_json(&read_key_file(path)?, path)
    }

    pub(super) fn from_json(contents: &str, path: &str) -> Result<Self, MsigError> {
        let bytes: Zeroizing<Vec<u8>> =
            Zeroizing::new(serde_json::from_str(contents).map_err(|e| {
                MsigError::Signing(format!("failed to parse keypair JSON from {path}: {e}"))
            })?);

        if bytes.len() != 64 {
            return Err(MsigError::Signing(format!(
                "invalid keypair file {path}: expected 64 bytes, got {}",
                bytes.len()
            )));
        }

        let secret_arr =
            Zeroizing::new(<[u8; 32]>::try_from(&bytes[..32]).map_err(|_| {
                MsigError::Signing("failed to extract secret key bytes".to_string())
            })?);
        let stored_pubkey = <[u8; 32]>::try_from(&bytes[32..64])
            .map_err(|_| MsigError::Signing("failed to extract public key bytes".to_string()))?;
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&secret_arr);
        let derived_pubkey = signing_key.verifying_key().to_bytes();
        if derived_pubkey != stored_pubkey {
            return Err(MsigError::Signing(format!(
                "invalid keypair file {path}: public key does not match secret key"
            )));
        }

        let pubkey = solana_pubkey::Pubkey::from(stored_pubkey);
        let mut secret = Zeroizing::new(Vec::with_capacity(32));
        secret.extend_from_slice(&*secret_arr);

        Ok(Self { pubkey, secret })
    }
}

impl Signer for KeypairSigner {
    fn pubkey(&self) -> solana_pubkey::Pubkey {
        self.pubkey
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, MsigError> {
        let mut secret_bytes = Zeroizing::new(
            <[u8; 32]>::try_from(self.secret.as_slice())
                .map_err(|_| MsigError::Signing("invalid secret key length".to_string()))?,
        );

        let signing_key = ed25519_dalek::SigningKey::from_bytes(&secret_bytes);
        secret_bytes.zeroize();
        let signature: ed25519_dalek::Signature =
            ed25519_dalek::Signer::sign(&signing_key, message);

        Ok(signature.to_bytes().to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_file_not_found() {
        let result = KeypairSigner::from_file("/nonexistent/path.json");
        assert!(result.is_err());
    }

    fn write_temp_keypair(bytes: &[u8]) -> std::path::PathBuf {
        let unique = format!(
            "msig-keypair-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let path = std::env::temp_dir().join(unique);
        std::fs::write(&path, serde_json::to_string(bytes).unwrap_or_default())
            .unwrap_or_else(|e| panic!("{e}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        path
    }

    #[test]
    fn from_file_rejects_mismatched_public_key() {
        let secret = [9u8; 32];
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&secret);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&secret);
        bytes.extend_from_slice(signing_key.verifying_key().as_bytes());
        bytes[63] ^= 1;

        let path = write_temp_keypair(&bytes);
        let result = KeypairSigner::from_file(&path.to_string_lossy());
        let _ = std::fs::remove_file(path);

        assert!(matches!(result, Err(MsigError::Signing(_))));
    }
}
