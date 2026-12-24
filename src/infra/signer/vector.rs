//! Keys that the Vector program checks on-chain.
//!
//! The member is the key's Vector account. The key signs instructions, and the
//! program runs them with that account as the signer. A wallet signs and pays for
//! the transaction.

use fips204::traits::{KeyGen, SerDes, Signer as _};
use fn_dsa::{KeyPairGenerator, SigningKey};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use solana_address::Address;
use solana_message::v1::{Message, TransactionConfig, MAX_TRANSACTION_SIZE};
use solana_pubkey::Pubkey;
use vector_instruction as sdk;
use vector_signer::{Account, Approval, Key, Options, SignError, VectorAccount};
use zeroize::{Zeroize, Zeroizing};

use super::{Limits, OnChainSigner, Registration, Signer};
use crate::error::MsigError;
use crate::infra::instruction::{AccountMeta, Instruction};
use crate::infra::rpc::{AccountData, RpcProvider};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    MlDsa44,
    Falcon512,
    Ed25519,
}

impl Scheme {
    const ALL: [Self; 3] = [Self::MlDsa44, Self::Falcon512, Self::Ed25519];

    fn verifier(self) -> Address {
        match self {
            Self::MlDsa44 => vector_mldsa44::ID,
            Self::Falcon512 => vector_falcon512::ID,
            Self::Ed25519 => vector_ed25519::ID,
        }
    }

    /// Compute units that authorizing adds, rounded up from the most measured over
    /// 8 keys: 267K, 180K and 11K.
    fn authorize_units(self) -> u64 {
        match self {
            Self::MlDsa44 => 300_000,
            Self::Falcon512 => 200_000,
            Self::Ed25519 => 20_000,
        }
    }

    /// SOL for the registration and first proposals. Only advice: the rent that
    /// the user confirms comes from the RPC.
    pub fn suggested_balance(self) -> &'static str {
        match self {
            Self::MlDsa44 => "0.08",
            Self::Falcon512 | Self::Ed25519 => "0.03",
        }
    }

    fn badge(self) -> String {
        crate::output::table::badge(match self {
            Self::MlDsa44 => "ML-DSA-44",
            Self::Falcon512 => "FALCON-512",
            Self::Ed25519 => "ED25519",
        })
    }

    pub fn title(self) -> String {
        let kind = match self {
            Self::MlDsa44 | Self::Falcon512 => "post-quantum key",
            Self::Ed25519 => "Vector key",
        };
        format!("{kind} {}", self.badge())
    }

    fn account(self, seed: &[u8; 32]) -> Result<Box<dyn VectorKey>, SignError> {
        Ok(match self {
            Self::MlDsa44 => {
                let (public_key, _) = fips204::ml_dsa_44::KG::keygen_from_seed(seed);
                Box::new(Account::new(vector_mldsa44::MlDsa44::new(
                    public_key.into_bytes(),
                )))
            }
            Self::Falcon512 => {
                let (_, public_key) = falcon512_keypair(seed);
                let key = vector_falcon512::Falcon512::try_from(&public_key)
                    .map_err(|e| format!("invalid Falcon-512 public key: {e:?}"))?;
                Box::new(Account::new(key))
            }
            Self::Ed25519 => {
                let key = ed25519_dalek::SigningKey::from_bytes(seed);
                Box::new(Account::new(vector_ed25519::Ed25519::new(
                    key.verifying_key().to_bytes(),
                )))
            }
        })
    }

    fn sign(self, seed: &[u8; 32], message: &[u8]) -> Result<Vec<u8>, SignError> {
        match self {
            Self::MlDsa44 => {
                let (_, key) = fips204::ml_dsa_44::KG::keygen_from_seed(seed);
                Ok(key.try_sign(message, &[])?.to_vec())
            }
            Self::Falcon512 => {
                let (secret_key, _) = falcon512_keypair(seed);
                let mut key = fn_dsa::SigningKeyStandard::decode(&*secret_key)
                    .ok_or("invalid Falcon-512 secret key")?;
                let mut signature = vec![0; vector_falcon512::SIGNATURE_LEN];
                key.sign(
                    &mut OsRng,
                    &fn_dsa::DOMAIN_NONE,
                    &fn_dsa::HASH_ID_ORIGINAL_FALCON,
                    message,
                    &mut signature,
                );
                Ok(signature)
            }
            Self::Ed25519 => {
                let key = ed25519_dalek::SigningKey::from_bytes(seed);
                Ok(ed25519_dalek::Signer::sign(&key, message)
                    .to_bytes()
                    .to_vec())
            }
        }
    }
}

type Falcon512Secret = Zeroizing<[u8; fn_dsa::sign_key_size(fn_dsa::FN_DSA_LOGN_512)]>;

fn falcon512_keypair(seed: &[u8; 32]) -> (Falcon512Secret, [u8; vector_falcon512::PUBLIC_KEY_LEN]) {
    /// `keygen` takes its 32-byte seed from an RNG, so this one returns ours.
    struct Seed<'a>(&'a [u8; 32]);
    impl fn_dsa::CryptoRng for Seed<'_> {}
    impl RngCore for Seed<'_> {
        fn next_u32(&mut self) -> u32 {
            rand_core::impls::next_u32_via_fill(self)
        }
        fn next_u64(&mut self) -> u64 {
            rand_core::impls::next_u64_via_fill(self)
        }
        fn fill_bytes(&mut self, dest: &mut [u8]) {
            dest.copy_from_slice(self.0);
        }
        fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
            self.fill_bytes(dest);
            Ok(())
        }
    }

    let mut secret_key = Zeroizing::new([0; fn_dsa::sign_key_size(fn_dsa::FN_DSA_LOGN_512)]);
    let mut public_key = [0; vector_falcon512::PUBLIC_KEY_LEN];
    fn_dsa::KeyPairGeneratorStandard::default().keygen(
        fn_dsa::FN_DSA_LOGN_512,
        &mut Seed(seed),
        &mut *secret_key,
        &mut public_key,
    );
    (secret_key, public_key)
}

/// One per key, empty for those that are not Vector accounts.
pub fn badges(rpc: &dyn RpcProvider, keys: &[Pubkey]) -> Result<Vec<String>, MsigError> {
    let keys: Vec<String> = keys.iter().map(Pubkey::to_string).collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let accounts = rpc.get_multiple_accounts(&keys)?;
    Ok(accounts
        .iter()
        .map(|found| {
            let found = found.as_ref().filter(|a| is_vectors(a))?;
            let verifier = VectorAccount::load(&found.data).ok()?.verifier;
            let scheme = Scheme::ALL.into_iter().find(|s| s.verifier() == verifier)?;
            Some(scheme.badge())
        })
        .map(Option::unwrap_or_default)
        .collect())
}

fn is_vectors(account: &AccountData) -> bool {
    account.owner == vector_signer::ID.to_string()
}

fn write_key_file(path: &str, key: &impl Serialize) -> Result<(), MsigError> {
    use std::io::Write;

    // A buffer that grows leaves copies of the secret behind.
    let mut contents = Zeroizing::new(Vec::with_capacity(1024));
    serde_json::to_writer(&mut *contents, key)
        .map_err(|e| MsigError::Signing(format!("failed to serialize key: {e}")))?;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(path).map_err(MsigError::Io)?;
    out.write_all(&contents).map_err(MsigError::Io)?;
    out.sync_all().map_err(MsigError::Io)
}

/// An [`Account`] of any scheme.
trait VectorKey: Send + Sync {
    fn address(&self) -> Address;
    fn identity(&self) -> Vec<u8>;
    fn account_len(&self) -> usize;
    fn initialize(&self, payer: &Address) -> Result<Vec<sdk::Instruction>, SignError>;
    fn approve(&self, nonce: [u8; 32]) -> Approval;
}

impl<K: Key<Update = ()> + Send + Sync + 'static> VectorKey for Account<K> {
    fn address(&self) -> Address {
        self.address()
    }
    fn identity(&self) -> Vec<u8> {
        self.key().identity()
    }
    fn account_len(&self) -> usize {
        VectorAccount::HEADER_LEN + self.key().identity_len()
    }
    fn initialize(&self, payer: &Address) -> Result<Vec<sdk::Instruction>, SignError> {
        self.initialize(payer)
    }
    fn approve(&self, nonce: [u8; 32]) -> Approval {
        self.at(nonce, ())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    scheme: Scheme,
    /// Checked against the seed, to catch a damaged file before it signs.
    address: String,
    seed: [u8; 32],
}

impl Drop for KeyFile {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

pub struct VectorSigner {
    scheme: Scheme,
    seed: Zeroizing<[u8; 32]>,
    account: Box<dyn VectorKey>,
}

impl VectorSigner {
    pub fn create(scheme: Scheme, path: &str) -> Result<Self, MsigError> {
        let mut seed = Zeroizing::new([0; 32]);
        OsRng
            .try_fill_bytes(&mut *seed)
            .map_err(|e| MsigError::Signing(format!("failed to get OS entropy: {e}")))?;
        let signer = Self::new(scheme, seed)?;
        let file = KeyFile {
            scheme,
            address: signer.pubkey().to_string(),
            seed: *signer.seed,
        };
        write_key_file(path, &file)?;
        Ok(signer)
    }

    pub(super) fn from_json(contents: &str, path: &str) -> Result<Self, MsigError> {
        let file: KeyFile = serde_json::from_str(contents)
            .map_err(|e| MsigError::Signing(format!("{path} is not a key file: {e}")))?;
        let signer = Self::new(file.scheme, Zeroizing::new(file.seed))?;
        if signer.pubkey().to_string() != file.address {
            return Err(MsigError::Signing(format!(
                "{path} is damaged. Restore it from your backup"
            )));
        }
        Ok(signer)
    }

    fn new(scheme: Scheme, seed: Zeroizing<[u8; 32]>) -> Result<Self, MsigError> {
        let account = scheme.account(&seed).map_err(sign_error)?;
        Ok(Self {
            scheme,
            seed,
            account,
        })
    }

    /// `None` if the key is not registered.
    fn nonce(&self, rpc: &dyn RpcProvider) -> Result<Option<[u8; 32]>, MsigError> {
        let address = self.pubkey().to_string();
        let Some(found) = rpc.get_account_info(&address)? else {
            return Ok(None);
        };
        // Anyone can send lamports to an address before its account exists.
        if !is_vectors(&found) && found.data.is_empty() {
            return Ok(None);
        }
        // A migration keeps the address and changes the key.
        VectorAccount::load(&found.data)
            .ok()
            .filter(|header| {
                is_vectors(&found)
                    && header.verifier == self.scheme.verifier()
                    && VectorAccount::identity(&found.data) == Ok(&self.account.identity()[..])
            })
            .map(|header| Some(header.nonce))
            .ok_or_else(|| {
                MsigError::Signing(format!(
                    "Vector account {address} holds another key than this one"
                ))
            })
    }

    fn approval(&self, rpc: &dyn RpcProvider) -> Result<Approval, MsigError> {
        let nonce = self
            .nonce(rpc)?
            .ok_or_else(|| MsigError::Signing("this key is not registered yet".into()))?;
        Ok(self.account.approve(nonce))
    }
}

impl Signer for VectorSigner {
    fn pubkey(&self) -> Pubkey {
        Pubkey::from(self.account.address().to_bytes())
    }

    fn sign(&self, _message: &[u8]) -> Result<Vec<u8>, MsigError> {
        Err(MsigError::Signing(
            "a post-quantum key does not sign transactions".into(),
        ))
    }

    fn on_chain(&self) -> Option<&dyn OnChainSigner> {
        Some(self)
    }
}

impl OnChainSigner for VectorSigner {
    fn title(&self) -> String {
        self.scheme.title()
    }

    fn registration(
        &self,
        rpc: &dyn RpcProvider,
        payer: &Pubkey,
    ) -> Result<Option<Registration>, MsigError> {
        if self.nonce(rpc)?.is_some() {
            return Ok(None);
        }
        let instructions = self
            .account
            .initialize(&to_address(payer))
            .map_err(sign_error)?;
        Ok(Some(Registration {
            instructions: instructions.into_iter().map(from_sdk).collect(),
            account_len: self.account.account_len(),
        }))
    }

    fn check(
        &self,
        rpc: &dyn RpcProvider,
        payer: &Pubkey,
        ixs: &[Instruction],
    ) -> Result<u64, MsigError> {
        let ixs: Vec<_> = ixs.iter().map(to_sdk).collect();
        vector_signer::prepare(
            &[self.approval(rpc)?],
            &to_address(payer),
            &ixs,
            &options(u64::MAX),
        )
        .map_err(sign_error)?;
        Ok(self.scheme.authorize_units())
    }

    fn compile(
        &self,
        ixs: &[Instruction],
        payer: &Pubkey,
        blockhash: &str,
        limits: Limits,
    ) -> Result<Vec<u8>, MsigError> {
        // As in Agave's `execution_budget.rs`. v1 counts a missing limit as zero.
        const MAX_LOADED_ACCOUNTS_DATA_SIZE: u32 = 64 * 1024 * 1024;
        let failed = |e: String| MsigError::Transaction(format!("invalid transaction: {e}"));

        let ixs: Vec<_> = ixs.iter().map(to_sdk).collect();
        let blockhash = blockhash.parse().map_err(|e| failed(format!("{e}")))?;
        let config = TransactionConfig::empty()
            .with_priority_fee(limits.priority_fee)
            .with_compute_unit_limit(limits.compute_units)
            .with_loaded_accounts_data_size_limit(MAX_LOADED_ACCOUNTS_DATA_SIZE);
        let message = Message::try_compile_with_config(&to_address(payer), &ixs, blockhash, config)
            .map_err(|e| failed(e.to_string()))?;
        message.validate().map_err(|e| failed(e.to_string()))?;

        let bytes = message.serialize();
        let size = bytes.len() + 64 * usize::from(message.header.num_required_signatures);
        if size > MAX_TRANSACTION_SIZE {
            return Err(failed(format!(
                "{size} bytes; the most is {MAX_TRANSACTION_SIZE}"
            )));
        }
        Ok(bytes)
    }

    fn authorize(
        &self,
        rpc: &dyn RpcProvider,
        payer: &Pubkey,
        ixs: Vec<Instruction>,
    ) -> Result<Vec<Instruction>, MsigError> {
        let ixs: Vec<_> = ixs.iter().map(to_sdk).collect();
        let valid_until = rpc
            .get_slot()?
            .saturating_add(vector_signer::DEFAULT_VALID_SLOTS);
        let signing = self
            .approval(rpc)?
            .sign_with(|message| self.scheme.sign(&self.seed, message));
        let executed = vector_signer::execute(
            &mut [signing],
            &to_address(payer),
            &ixs,
            &options(valid_until),
        )
        .map_err(sign_error)?;
        Ok(executed.instructions.into_iter().map(from_sdk).collect())
    }
}

fn options(valid_until: u64) -> Options<'static> {
    Options {
        before: &[],
        after: &[],
        valid_until,
    }
}

fn sign_error(error: SignError) -> MsigError {
    MsigError::Signing(format!("Vector: {error}"))
}

fn to_address(key: &Pubkey) -> Address {
    Address::from(key.to_bytes())
}

// Vector's crates use a newer major version of Solana's types.
fn to_sdk(ix: &Instruction) -> sdk::Instruction {
    sdk::Instruction {
        program_id: to_address(&ix.program_id),
        accounts: ix
            .accounts
            .iter()
            .map(|meta| sdk::AccountMeta {
                pubkey: to_address(&meta.pubkey),
                is_signer: meta.is_signer,
                is_writable: meta.is_writable,
            })
            .collect(),
        data: ix.data.clone(),
    }
}

fn from_sdk(ix: sdk::Instruction) -> Instruction {
    Instruction {
        program_id: Pubkey::from(ix.program_id.to_bytes()),
        accounts: ix
            .accounts
            .into_iter()
            .map(|meta| AccountMeta {
                pubkey: Pubkey::from(meta.pubkey.to_bytes()),
                is_signer: meta.is_signer,
                is_writable: meta.is_writable,
            })
            .collect(),
        data: ix.data,
    }
}
