pub mod keypair;
#[cfg(feature = "ledger")]
pub mod ledger;
pub mod offline;
#[cfg(feature = "vector")]
pub mod vector;

use solana_pubkey::Pubkey;

use crate::error::MsigError;
use crate::infra::config::file::solana_keypair_path;
use crate::infra::instruction::Instruction;
use crate::infra::rpc::RpcProvider;

pub trait Signer: Send + Sync {
    fn pubkey(&self) -> Pubkey;
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, MsigError>;

    /// True for signers where signing triggers a separate trusted-device review.
    fn requires_device_review(&self) -> bool {
        false
    }

    /// Pays the fee and the rent of new accounts.
    fn payer(&self) -> Pubkey {
        self.pubkey()
    }

    /// `None` if this signer does not hold `key`.
    fn sign_as(&self, key: &Pubkey, message: &[u8]) -> Result<Option<Vec<u8>>, MsigError> {
        if *key == self.pubkey() {
            self.sign(message).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Set if a program checks the signature instead of the runtime.
    fn on_chain(&self) -> Option<&dyn OnChainSigner> {
        None
    }
}

/// Signs instructions, not transactions: a program checks the signature and runs
/// them as [`pubkey`](Signer::pubkey).
pub trait OnChainSigner {
    fn title(&self) -> String;

    /// `None` if the key is already on-chain.
    fn registration(
        &self,
        rpc: &dyn RpcProvider,
        payer: &Pubkey,
    ) -> Result<Option<Registration>, MsigError>;

    /// [`authorize`](Self::authorize) without signing. Returns the compute units
    /// that authorizing adds.
    fn check(
        &self,
        rpc: &dyn RpcProvider,
        payer: &Pubkey,
        ixs: &[Instruction],
    ) -> Result<u64, MsigError>;

    /// An unsigned v1 message, since these keys and signatures do not fit in a
    /// legacy transaction.
    fn compile(
        &self,
        ixs: &[Instruction],
        payer: &Pubkey,
        blockhash: &str,
        limits: Limits,
    ) -> Result<Vec<u8>, MsigError>;

    /// Wraps `ixs` with a signature that lets anyone run them. Call it only once
    /// the user has confirmed.
    fn authorize(
        &self,
        rpc: &dyn RpcProvider,
        payer: &Pubkey,
        ixs: Vec<Instruction>,
    ) -> Result<Vec<Instruction>, MsigError>;
}

/// What a v1 message sets in place of ComputeBudget instructions.
#[derive(Clone, Copy)]
pub struct Limits {
    pub compute_units: u32,
    /// For the whole transaction, in lamports.
    pub priority_fee: u64,
}

pub struct Registration {
    pub instructions: Vec<Instruction>,
    pub account_len: usize,
}

struct PaidBy {
    signer: Box<dyn Signer>,
    payer: Box<dyn Signer>,
}

impl Signer for PaidBy {
    fn pubkey(&self) -> Pubkey {
        self.signer.pubkey()
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, MsigError> {
        self.signer.sign(message)
    }

    fn requires_device_review(&self) -> bool {
        self.signer.requires_device_review() || self.payer.requires_device_review()
    }

    fn payer(&self) -> Pubkey {
        self.payer.pubkey()
    }

    fn sign_as(&self, key: &Pubkey, message: &[u8]) -> Result<Option<Vec<u8>>, MsigError> {
        match self.payer.sign_as(key, message)? {
            Some(signature) => Ok(Some(signature)),
            None => self.signer.sign_as(key, message),
        }
    }

    fn on_chain(&self) -> Option<&dyn OnChainSigner> {
        self.signer.on_chain()
    }
}

/// Resolve a signer from global options and config.
/// Priority: --ledger > --keypair > config keypair
/// A post-quantum key cannot pay, so `fee_payer` defaults to the Solana wallet.
pub fn resolve_signer(
    ledger_flag: Option<&str>,
    keypair_flag: Option<&str>,
    config_keypair: Option<&str>,
    fee_payer: Option<&str>,
) -> Result<Box<dyn Signer>, MsigError> {
    let signer = resolve_member(ledger_flag, keypair_flag, config_keypair)?;
    let payer = match fee_payer {
        Some(value) => resolve_keypair_value(value)?,
        None if signer.on_chain().is_none() => return Ok(signer),
        None => {
            let wallet = solana_keypair_path().filter(|path| path.exists());
            let wallet = wallet.ok_or_else(|| {
                MsigError::Config(
                    "a post-quantum key needs a fee payer. Run 'msig key create' to make one, or use --fee-payer <FILE>"
                        .into(),
                )
            })?;
            Box::new(keypair::KeypairSigner::from_file(
                &wallet.to_string_lossy(),
            )?)
        }
    };
    if payer.on_chain().is_some() {
        return Err(MsigError::Usage(
            "a post-quantum key can't pay fees. Use a Solana wallet or a Ledger as the fee payer"
                .into(),
        ));
    }
    Ok(Box::new(PaidBy { signer, payer }))
}

fn resolve_member(
    ledger_flag: Option<&str>,
    keypair_flag: Option<&str>,
    config_keypair: Option<&str>,
) -> Result<Box<dyn Signer>, MsigError> {
    if let Some(ledger_val) = ledger_flag {
        #[cfg(feature = "ledger")]
        {
            let signer = ledger::LedgerSigner::from_flag(ledger_val)?;
            return Ok(Box::new(signer));
        }
        #[cfg(not(feature = "ledger"))]
        {
            let _ = ledger_val;
            return Err(MsigError::Config(
                "Ledger support requires the 'ledger' feature. Rebuild with `cargo build --features ledger`.".to_string(),
            ));
        }
    }

    if let Some(path) = keypair_flag {
        return resolve_keypair_value(path);
    }

    if let Some(val) = config_keypair {
        return resolve_keypair_value(val);
    }

    Err(MsigError::Config(
        "no signer available. Run 'msig key create', or use --keypair <FILE> or --ledger."
            .to_string(),
    ))
}

fn resolve_keypair_value(value: &str) -> Result<Box<dyn Signer>, MsigError> {
    if value.starts_with("usb://ledger") {
        #[cfg(feature = "ledger")]
        {
            let (account, change) = ledger::parse_ledger_uri(value)?;
            return Ok(Box::new(ledger::LedgerSigner::new(account, change)));
        }
        #[cfg(not(feature = "ledger"))]
        {
            return Err(MsigError::Config(
                "keypair value uses 'usb://ledger' but the 'ledger' feature is not enabled. Rebuild with `cargo build --features ledger`.".to_string(),
            ));
        }
    }

    let expanded = if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = crate::infra::config::file::home_dir() {
            home.join(rest).to_string_lossy().into_owned()
        } else {
            value.to_string()
        }
    } else {
        value.to_string()
    };

    let contents = keypair::read_key_file(&expanded)?;
    // A post-quantum key file is a JSON object. A keypair file is an array.
    #[cfg(feature = "vector")]
    if contents.trim_start().starts_with('{') {
        return Ok(Box::new(vector::VectorSigner::from_json(
            &contents, &expanded,
        )?));
    }
    let signer = keypair::KeypairSigner::from_json(&contents, &expanded)?;
    Ok(Box::new(signer))
}
