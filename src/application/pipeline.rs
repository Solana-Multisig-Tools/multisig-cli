use base64::Engine;
use sha2::{Digest, Sha256};
use solana_pubkey::Pubkey;
use zeroize::Zeroizing;

use crate::error::MsigError;
use crate::infra::config::Config;
use crate::infra::instruction::Instruction;
use crate::infra::rpc::RpcProvider;
use crate::infra::signer::{Limits, OnChainSigner, Signer};
use crate::output::{format_addr, format_sol};

const COMPUTE_BUDGET_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("ComputeBudget111111111111111111111111111111");
const LAMPORTS_PER_SIGNATURE: u64 = 5000;
const VECTOR_PROGRAM: &str = "vector6ET6FCE7SuVSX4sySruk7LmVKbgrHKfGZMeny";
/// The first byte of a v1 message. Its account keys start at byte 42.
const V1_PREFIX: u8 = 129;
/// As in Agave's `execution_budget.rs`.
const MAX_COMPUTE_UNITS: u32 = 1_400_000;
const MAX_ACCOUNT_KEYS: usize = 256;
const MAX_SIGNATURES: usize = u8::MAX as usize;
const MAX_COMPILED_INSTRUCTION_ACCOUNTS: usize = 256;
const MAX_SHORT_VEC_ITEMS: usize = u16::MAX as usize;
const MAX_VAULT_MESSAGE_ITEMS: usize = u8::MAX as usize;
const MAX_U16_BYTES: usize = u16::MAX as usize;

pub struct PreparedTransaction {
    pub instructions: Vec<Instruction>,
    pub description: String,
    pub review_instructions: Vec<Instruction>,
    pub extra_signers: Vec<Zeroizing<[u8; 64]>>,
}

pub struct TransactionSummary {
    pub description: String,
    pub instructions: Vec<InstructionDisplay>,
    pub review_instructions: Vec<InstructionDisplay>,
    pub estimated_fee: u64,
}

pub struct InstructionDisplay {
    pub program: String,
    pub accounts_count: usize,
    pub data_len: usize,
    pub decoded: Option<String>,
}

pub fn message_hash_base58(message: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(message);
    bs58::encode(hasher.finalize()).into_string()
}

/// Returns a stack-allocated compact-u16 encoding (1-3 bytes).
fn encode_compact_u16(value: u16) -> ([u8; 3], usize) {
    let mut buf = [0u8; 3];
    let mut val = value;
    let mut len = 0;
    loop {
        let mut elem = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            elem |= 0x80;
        }
        buf[len] = elem;
        len += 1;
        if val == 0 {
            break;
        }
    }
    (buf, len)
}

fn checked_u16_len(len: usize, what: &str) -> Result<u16, MsigError> {
    u16::try_from(len)
        .map_err(|_| MsigError::Transaction(format!("{what} length {len} exceeds u16::MAX")))
}

fn checked_u8_len(len: usize, what: &str) -> Result<u8, MsigError> {
    u8::try_from(len)
        .map_err(|_| MsigError::Transaction(format!("{what} length {len} exceeds u8::MAX")))
}

fn checked_account_key_count(len: usize) -> Result<u16, MsigError> {
    if len > MAX_ACCOUNT_KEYS {
        return Err(MsigError::Transaction(format!(
            "transaction references {len} account keys; max supported is {MAX_ACCOUNT_KEYS}"
        )));
    }
    checked_u16_len(len, "account keys")
}

#[derive(Clone, Copy)]
struct AccountEntry {
    key: Pubkey,
    is_signer: bool,
    is_writable: bool,
}

fn upsert_account(
    accounts: &mut Vec<AccountEntry>,
    key: Pubkey,
    is_signer: bool,
    is_writable: bool,
) {
    if let Some(existing) = accounts.iter_mut().find(|entry| entry.key == key) {
        existing.is_signer |= is_signer;
        existing.is_writable |= is_writable;
    } else {
        accounts.push(AccountEntry {
            key,
            is_signer,
            is_writable,
        });
    }
}

fn push_compact_len(buf: &mut Vec<u8>, len: usize, what: &str) -> Result<(), MsigError> {
    let len = checked_u16_len(len, what)?;
    let (b, l) = encode_compact_u16(len);
    buf.extend_from_slice(&b[..l]);
    Ok(())
}

fn read_compact_len(buf: &[u8], offset: &mut usize, what: &str) -> Result<usize, MsigError> {
    let mut len = 0usize;
    let mut shift = 0usize;
    for _ in 0..3 {
        let byte = *buf
            .get(*offset)
            .ok_or_else(|| MsigError::Transaction(format!("{what} compact length is truncated")))?;
        *offset += 1;
        len |= ((byte & 0x7f) as usize) << shift;
        if byte & 0x80 == 0 {
            return Ok(len);
        }
        shift += 7;
    }
    Err(MsigError::Transaction(format!(
        "{what} compact length exceeds u16::MAX"
    )))
}

fn required_signers_from_message(message: &[u8]) -> Result<Vec<Pubkey>, MsigError> {
    if message.len() < 3 {
        return Err(MsigError::Transaction(
            "message is too short to contain a Solana header".into(),
        ));
    }
    if message[0] == V1_PREFIX {
        let (keys, _) = message.get(42..).unwrap_or_default().as_chunks::<32>();
        return Ok(keys
            .iter()
            .take(message[1].into())
            .map(|key| Pubkey::from(*key))
            .collect());
    }
    if message[0] & 0x80 != 0 {
        return Err(MsigError::Transaction(
            "versioned messages are not supported by this transaction pipeline".into(),
        ));
    }

    let required_signatures = message[0] as usize;
    let mut offset = 3usize;
    let account_count = read_compact_len(message, &mut offset, "account keys")?;
    if account_count < required_signatures {
        return Err(MsigError::Transaction(format!(
            "message requires {required_signatures} signatures but only has {account_count} account keys"
        )));
    }

    let keys_len = account_count
        .checked_mul(32)
        .ok_or_else(|| MsigError::Transaction("message account key length overflow".into()))?;
    if message.len().saturating_sub(offset) < keys_len {
        return Err(MsigError::Transaction(
            "message is truncated before account keys".into(),
        ));
    }

    let mut signers = Vec::with_capacity(required_signatures);
    for i in 0..required_signatures {
        let start = offset + i * 32;
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&message[start..start + 32]);
        signers.push(Pubkey::from(bytes));
    }
    Ok(signers)
}

fn extra_signer_pubkey(keypair_bytes: &[u8; 64]) -> Result<Pubkey, MsigError> {
    let secret_arr = <&[u8; 32]>::try_from(&keypair_bytes[..32])
        .map_err(|_| MsigError::Signing("invalid extra signer secret key".into()))?;
    let stored_pubkey = <[u8; 32]>::try_from(&keypair_bytes[32..64])
        .map_err(|_| MsigError::Signing("invalid extra signer public key".into()))?;
    let signing_key = ed25519_dalek::SigningKey::from_bytes(secret_arr);
    let derived_pubkey = signing_key.verifying_key().to_bytes();
    if derived_pubkey != stored_pubkey {
        return Err(MsigError::Signing(
            "extra signer public key does not match secret key".into(),
        ));
    }
    Ok(Pubkey::from(derived_pubkey))
}

fn sign_message(
    message: &[u8],
    signer: &dyn Signer,
    extra_signers: &[Zeroizing<[u8; 64]>],
) -> Result<Vec<[u8; 64]>, MsigError> {
    let mut signatures = Vec::new();
    for key in required_signers_from_message(message)? {
        if let Some(signature) = signer.sign_as(&key, message)? {
            signatures.push(
                signature
                    .try_into()
                    .map_err(|_| MsigError::Signing("signature is not 64 bytes".into()))?,
            );
            continue;
        }
        let mut found = None;
        for keypair in extra_signers {
            if extra_signer_pubkey(keypair)? == key {
                found = Some(keypair);
            }
        }
        let keypair = found.ok_or_else(|| {
            MsigError::Signing(format!("the transaction needs a signature from {key}"))
        })?;
        let secret = <&[u8; 32]>::try_from(&keypair[..32])
            .map_err(|_| MsigError::Signing("invalid extra signer key".into()))?;
        let secret = ed25519_dalek::SigningKey::from_bytes(secret);
        signatures.push(ed25519_dalek::Signer::sign(&secret, message).to_bytes());
    }
    Ok(signatures)
}

fn build_message(
    instructions: &[Instruction],
    payer: &Pubkey,
    blockhash: &[u8; 32],
) -> Result<Vec<u8>, MsigError> {
    use std::collections::HashMap;

    if instructions.len() > MAX_SHORT_VEC_ITEMS {
        return Err(MsigError::Transaction(format!(
            "transaction has {} instructions; max supported is {MAX_SHORT_VEC_ITEMS}",
            instructions.len()
        )));
    }

    let mut accounts = Vec::new();
    upsert_account(&mut accounts, *payer, true, true);

    for (ix_idx, ix) in instructions.iter().enumerate() {
        if ix.accounts.len() > MAX_COMPILED_INSTRUCTION_ACCOUNTS {
            return Err(MsigError::Transaction(format!(
                "instruction #{ix_idx} references {} accounts; max supported is {MAX_COMPILED_INSTRUCTION_ACCOUNTS}",
                ix.accounts.len()
            )));
        }
        if ix.data.len() > MAX_SHORT_VEC_ITEMS {
            return Err(MsigError::Transaction(format!(
                "instruction #{ix_idx} data is {} bytes; max supported is {MAX_SHORT_VEC_ITEMS}",
                ix.data.len()
            )));
        }
        for meta in &ix.accounts {
            upsert_account(&mut accounts, meta.pubkey, meta.is_signer, meta.is_writable);
        }
        upsert_account(&mut accounts, ix.program_id, false, false);
    }

    let mut signer_writable: Vec<Pubkey> = Vec::new();
    let mut signer_readonly: Vec<Pubkey> = Vec::new();
    let mut nonsigner_writable: Vec<Pubkey> = Vec::new();
    let mut nonsigner_readonly: Vec<Pubkey> = Vec::new();

    for entry in &accounts {
        if entry.key == *payer {
            continue;
        }

        if entry.is_signer && entry.is_writable {
            signer_writable.push(entry.key);
        } else if entry.is_signer {
            signer_readonly.push(entry.key);
        } else if entry.is_writable {
            nonsigner_writable.push(entry.key);
        } else {
            nonsigner_readonly.push(entry.key);
        }
    }

    signer_writable.sort_unstable();
    signer_readonly.sort_unstable();
    nonsigner_writable.sort_unstable();
    nonsigner_readonly.sort_unstable();

    let required_signatures = 1 + signer_writable.len() + signer_readonly.len();
    if required_signatures > MAX_SIGNATURES {
        return Err(MsigError::Transaction(format!(
            "transaction requires {required_signatures} signatures; max supported is {MAX_SIGNATURES}"
        )));
    }

    let num_required_signatures = checked_u8_len(required_signatures, "required signatures")?;
    let num_readonly_signed = checked_u8_len(signer_readonly.len(), "readonly signer count")?;
    let num_readonly_unsigned = checked_u8_len(nonsigner_readonly.len(), "readonly account count")?;

    let mut ordered_keys: Vec<Pubkey> = Vec::new();
    ordered_keys.push(*payer);
    ordered_keys.extend_from_slice(&signer_writable);
    ordered_keys.extend_from_slice(&signer_readonly);
    ordered_keys.extend_from_slice(&nonsigner_writable);
    ordered_keys.extend_from_slice(&nonsigner_readonly);

    checked_account_key_count(ordered_keys.len())?;

    let key_map: HashMap<Pubkey, u8> = ordered_keys
        .iter()
        .enumerate()
        .map(|(i, k)| (*k, i as u8))
        .collect();

    let mut msg = Vec::new();
    msg.push(num_required_signatures);
    msg.push(num_readonly_signed);
    msg.push(num_readonly_unsigned);

    push_compact_len(&mut msg, ordered_keys.len(), "account keys")?;
    for key in &ordered_keys {
        msg.extend_from_slice(key.as_ref());
    }
    msg.extend_from_slice(blockhash);

    push_compact_len(&mut msg, instructions.len(), "instructions")?;
    for ix in instructions {
        let program_index = key_map
            .get(&ix.program_id)
            .copied()
            .ok_or_else(|| MsigError::Transaction("program id missing from account keys".into()))?;
        msg.push(program_index);
        push_compact_len(&mut msg, ix.accounts.len(), "instruction accounts")?;
        for meta in &ix.accounts {
            let account_index = key_map.get(&meta.pubkey).copied().ok_or_else(|| {
                MsigError::Transaction("instruction account missing from account keys".into())
            })?;
            msg.push(account_index);
        }
        push_compact_len(&mut msg, ix.data.len(), "instruction data")?;
        msg.extend_from_slice(&ix.data);
    }

    Ok(msg)
}

fn padded_compute_unit_limit(units_consumed: u64) -> u32 {
    let padded = units_consumed.saturating_mul(11).saturating_add(9) / 10;
    let bounded = padded.max(10_000).min(u64::from(u32::MAX));
    bounded as u32
}

/// Compile a deterministic legacy Solana message for external signing.
pub fn compile_legacy_message(
    instructions: &[Instruction],
    payer: &Pubkey,
    recent_blockhash: &str,
) -> Result<Vec<u8>, MsigError> {
    let blockhash_bytes: [u8; 32] = bs58::decode(recent_blockhash)
        .into_vec()
        .map_err(|e| MsigError::Transaction(format!("invalid blockhash: {e}")))?
        .try_into()
        .map_err(|_| MsigError::Transaction("blockhash not 32 bytes".into()))?;
    build_message(instructions, payer, &blockhash_bytes)
}

pub fn compile_unsigned_legacy_transaction_base64(
    instructions: &[Instruction],
    payer: &Pubkey,
    recent_blockhash: &str,
) -> Result<String, MsigError> {
    let message = compile_legacy_message(instructions, payer, recent_blockhash)?;
    unsigned_base64(&message)
}

/// The transaction `signer` would send for `instructions`, without signatures, for
/// simulation: v1 for a post-quantum key, after the checks its signing makes.
pub fn compile_unsigned_transaction_base64(
    rpc: &dyn RpcProvider,
    signer: &dyn Signer,
    instructions: &[Instruction],
    recent_blockhash: &str,
) -> Result<String, MsigError> {
    let payer = signer.payer();
    let Some(key) = signer.on_chain() else {
        return compile_unsigned_legacy_transaction_base64(instructions, &payer, recent_blockhash);
    };
    key.check(rpc, &payer, instructions)?;
    let limits = Limits {
        compute_units: MAX_COMPUTE_UNITS,
        priority_fee: 0,
    };
    unsigned_base64(&key.compile(instructions, &payer, recent_blockhash, limits)?)
}

fn unsigned_base64(message: &[u8]) -> Result<String, MsigError> {
    let required_signers = required_signers_from_message(message)?;
    let wire = wire_transaction(message, &vec![[0u8; 64]; required_signers.len()])?;
    Ok(base64::engine::general_purpose::STANDARD.encode(wire))
}

fn wire_transaction(message: &[u8], signatures: &[[u8; 64]]) -> Result<Vec<u8>, MsigError> {
    if message.first() == Some(&V1_PREFIX) {
        return Ok([message, signatures.as_flattened()].concat());
    }
    let num_signers = signatures.len();
    if num_signers > MAX_SIGNATURES {
        return Err(MsigError::Transaction(format!(
            "transaction has {num_signers} signers; max supported is {MAX_SIGNATURES}"
        )));
    }
    let mut wire = Vec::new();
    push_compact_len(&mut wire, num_signers, "signatures")?;
    wire.extend_from_slice(signatures.as_flattened());
    wire.extend_from_slice(message);
    Ok(wire)
}

/// The pipeline every write operation goes through.
/// Returns `Some(signature)` on success, `None` on dry-run.
/// Execute a prepared transaction through the full pipeline.
/// When `quiet` is true, suppresses interactive output (for JSON mode).
pub fn execute_transaction(
    rpc: &dyn RpcProvider,
    signer: &dyn Signer,
    prepared: PreparedTransaction,
    config: &Config,
    dry_run: bool,
    skip_confirm: bool,
) -> Result<Option<String>, MsigError> {
    execute_transaction_inner(rpc, signer, prepared, config, dry_run, skip_confirm, false)
}

/// Same as execute_transaction but with quiet mode for JSON output.
pub fn execute_transaction_quiet(
    rpc: &dyn RpcProvider,
    signer: &dyn Signer,
    prepared: PreparedTransaction,
    config: &Config,
    dry_run: bool,
    skip_confirm: bool,
) -> Result<Option<String>, MsigError> {
    execute_transaction_inner(rpc, signer, prepared, config, dry_run, skip_confirm, true)
}

fn execute_transaction_inner(
    rpc: &dyn RpcProvider,
    signer: &dyn Signer,
    prepared: PreparedTransaction,
    config: &Config,
    dry_run: bool,
    skip_confirm: bool,
    quiet: bool,
) -> Result<Option<String>, MsigError> {
    // Creating a multisig, for example, needs no signature from the member.
    let on_chain = signer
        .on_chain()
        .filter(|_| is_signer_of(&signer.pubkey(), &prepared.instructions));
    if let Some(key) = on_chain {
        register(rpc, signer, key, config, dry_run, skip_confirm)?;
    }
    let report = if quiet { Report::Quiet } else { Report::Full };
    run_transaction(
        rpc,
        signer,
        on_chain,
        prepared,
        config,
        dry_run,
        skip_confirm,
        report,
    )
}

fn is_signer_of(key: &Pubkey, instructions: &[Instruction]) -> bool {
    instructions
        .iter()
        .flat_map(|ix| &ix.accounts)
        .any(|meta| meta.is_signer && meta.pubkey == *key)
}

/// What [`run_transaction`] tells the user.
#[derive(Clone, Copy, PartialEq)]
enum Report {
    /// The summary, the question, and the progress.
    Full,
    /// The summary and the question, on stderr. For a payment the user did not
    /// ask for by name, whatever stdout is.
    Summary,
    /// Nothing, unless a device shows the transaction.
    Quiet,
}

/// Puts a key on-chain the first time it signs. Asks first, in every output mode:
/// only `--yes` approves the cost without a prompt.
fn register(
    rpc: &dyn RpcProvider,
    signer: &dyn Signer,
    key: &dyn OnChainSigner,
    config: &Config,
    dry_run: bool,
    skip_confirm: bool,
) -> Result<(), MsigError> {
    /// Fees and rent of the first proposals and votes.
    const FIRST_TRANSACTIONS: u64 = 20_000_000;
    let payer = signer.payer();
    let Some(registration) = key.registration(rpc, &payer)? else {
        return Ok(());
    };

    let rent = rpc.get_minimum_balance_for_rent_exemption(registration.account_len)?;
    let balance = rpc
        .get_account_info(&payer.to_string())?
        .map_or(0, |account| account.lamports);
    eprintln!();
    eprintln!("  First use of this key. It must be registered on-chain before it can sign.");
    eprintln!(
        "  That costs {} SOL of rent, once, and the fee below.",
        format_sol(rent)
    );
    eprintln!();
    eprintln!("  Key:       {} {}", signer.pubkey(), key.title());
    eprintln!("  Fee payer: {payer} ({} SOL)", format_sol(balance));
    eprintln!();
    let missing = (rent + FIRST_TRANSACTIONS).saturating_sub(balance);
    if missing > 0 {
        return Err(MsigError::Transaction(format!(
            "your fee payer needs {} SOL more. Send it to {payer}, then run this again",
            format_sol(missing.next_multiple_of(10_000_000))
        )));
    }
    let prepared = PreparedTransaction {
        instructions: registration.instructions,
        description: "Register your key".into(),
        review_instructions: vec![],
        extra_signers: vec![],
    };
    let sent = run_transaction(
        rpc,
        signer,
        None,
        prepared,
        config,
        dry_run,
        skip_confirm,
        Report::Summary,
    )?;
    if dry_run {
        // Not `Ok`: the RPC never saw the instructions the user asked about.
        return Err(MsigError::Transaction(
            "dry run: nothing was sent. Registering this key simulates, but what it would sign can be simulated only once it is registered"
                .into(),
        ));
    }
    if key.registration(rpc, &payer)?.is_some() {
        return Err(MsigError::Transaction(format!(
            "{} was sent to register your key, but is not confirmed yet. Run this again in a moment",
            sent.unwrap_or_default()
        )));
    }
    eprintln!("Registered.");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_transaction(
    rpc: &dyn RpcProvider,
    signer: &dyn Signer,
    on_chain: Option<&dyn OnChainSigner>,
    prepared: PreparedTransaction,
    config: &Config,
    dry_run: bool,
    skip_confirm: bool,
    report: Report,
) -> Result<Option<String>, MsigError> {
    let quiet = report != Report::Full;
    let description = prepared.description;
    let payer = signer.payer();
    let v1 = signer.on_chain();
    let compile = |ixs: &[Instruction], limits| {
        let (blockhash, _) = rpc.get_latest_blockhash()?;
        match v1 {
            Some(key) => key.compile(ixs, &payer, &blockhash, limits),
            None => compile_legacy_message(ixs, &payer, &blockhash),
        }
    };
    let mut limits = Limits {
        compute_units: MAX_COMPUTE_UNITS,
        priority_fee: 0,
    };

    // Phase 1: Simulate
    let authorize_units = match on_chain {
        Some(key) => key.check(rpc, &payer, &prepared.instructions)?,
        None => 0,
    };
    let sim_message = compile(&prepared.instructions, limits)?;
    let signature_count = required_signers_from_message(&sim_message)?.len();
    let sim_wire = wire_transaction(&sim_message, &vec![[0u8; 64]; signature_count])?;
    let sim_b64 = base64::engine::general_purpose::STANDARD.encode(&sim_wire);

    let sim_result = rpc.simulate_transaction(&sim_b64)?;
    if let Some(ref err) = sim_result.err {
        if !sim_result.logs.is_empty() {
            eprintln!("Simulation logs:");
            for log in &sim_result.logs {
                eprintln!("  {log}");
            }
        }
        return Err(MsigError::SimulationFailed(explain_failure(
            rpc, signer, err,
        )));
    }

    let units_consumed = sim_result.units_consumed;

    // Phase 2: Rebuild with ComputeBudget
    let mut final_instructions = Vec::new();
    let mut legacy_priority_fee = 0;
    if config.priority_fee > 0 && v1.is_some() {
        let units = padded_compute_unit_limit(units_consumed + authorize_units);
        limits.compute_units = units.min(MAX_COMPUTE_UNITS);
        limits.priority_fee = config
            .priority_fee
            .saturating_mul(limits.compute_units.into())
            .div_ceil(1_000_000);
    } else if config.priority_fee > 0 {
        let cu_limit = padded_compute_unit_limit(units_consumed);
        legacy_priority_fee = config
            .priority_fee
            .saturating_mul(cu_limit.into())
            .div_ceil(1_000_000);
        let mut cu_limit_data = Vec::with_capacity(5);
        cu_limit_data.push(2u8);
        cu_limit_data.extend_from_slice(&cu_limit.to_le_bytes());
        final_instructions.push(Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: vec![],
            data: cu_limit_data,
        });

        let mut cu_price_data = Vec::with_capacity(9);
        cu_price_data.push(3u8);
        cu_price_data.extend_from_slice(&config.priority_fee.to_le_bytes());
        final_instructions.push(Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: vec![],
            data: cu_price_data,
        });
    }
    final_instructions.extend(prepared.instructions);

    // An on-chain signer signs only after the user confirms, so its message is not
    // final yet.
    let message = match v1 {
        Some(_) => None,
        None => Some(compile(&final_instructions, limits)?),
    };
    // What the runtime charges: each signature the message asks for, and the
    // compute limit at the configured price.
    let estimated_fee = match &message {
        None => {
            // The runtime does not charge for a signature that a program checks.
            let signatures = signature_count - usize::from(on_chain.is_some());
            LAMPORTS_PER_SIGNATURE * signatures as u64 + limits.priority_fee
        }
        Some(message) => {
            let signatures = required_signers_from_message(message)?.len();
            LAMPORTS_PER_SIGNATURE * signatures as u64 + legacy_priority_fee
        }
    };

    // Phase 3: Display and confirm before any signer approval.
    let show = report != Report::Quiet || signer.requires_device_review();
    if show {
        let summary = build_summary(
            &description,
            &final_instructions,
            &prepared.review_instructions,
            estimated_fee,
            config.truncate_addresses,
        );
        display_summary(&summary);
        if on_chain.is_some() || v1.is_none() {
            display_signer(signer);
        } else {
            eprintln!("  Signing as: {payer}\n");
        }
        if let Some(message) = &message {
            display_message_hash(message);
        }
    }

    if dry_run {
        if show {
            eprintln!("Dry run: transaction simulated successfully");
        }
        return Ok(None);
    }

    if !skip_confirm && show {
        confirm()?;
    }

    // Phase 4: Sign
    let message_bytes = match message {
        Some(message) => message,
        None => {
            let instructions = match on_chain {
                Some(key) => key.authorize(rpc, &payer, final_instructions)?,
                None => final_instructions,
            };
            let message = compile(&instructions, limits)?;
            if signer.requires_device_review() {
                display_message_hash(&message);
                eprintln!("  This needs version 1.18.0 or later of the Ledger's Solana app.");
            }
            message
        }
    };
    let signatures = sign_message(&message_bytes, signer, &prepared.extra_signers)?;

    // Phase 5: Wire format
    let wire_tx = wire_transaction(&message_bytes, &signatures)?;
    let tx_base64 = base64::engine::general_purpose::STANDARD.encode(&wire_tx);

    // Phase 6: Send and confirm
    let signature = rpc.send_transaction(&tx_base64)?;
    if !quiet {
        println!("Transaction sent: {signature}");
    }

    if !quiet {
        eprintln!("Waiting for confirmation...");
    }
    let commitment = &config.commitment;
    let start = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(60);
    let mut delay = std::time::Duration::from_millis(500);
    let max_delay = std::time::Duration::from_secs(4);

    loop {
        let statuses = rpc.get_signature_statuses(&[&signature])?;
        if let Some(Some(status)) = statuses.into_iter().next() {
            if status.err.is_some() {
                let err_str = status
                    .err
                    .as_ref()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "unknown error".to_string());
                return Err(MsigError::Transaction(format!(
                    "transaction failed: {err_str}"
                )));
            }
            let confirmed = match commitment.as_str() {
                "finalized" => status
                    .confirmation_status
                    .as_deref()
                    .map(|s| s == "finalized")
                    .unwrap_or(false),
                _ => status
                    .confirmation_status
                    .as_deref()
                    .map(|s| s == "confirmed" || s == "finalized")
                    .unwrap_or(false),
            };
            if confirmed {
                if !quiet {
                    eprintln!("Confirmed.");
                }
                return Ok(Some(signature));
            }
        }

        if start.elapsed() >= timeout {
            if !quiet {
                eprintln!("Warning: confirmation timed out after 60s. Transaction may still land.");
            }
            return Ok(Some(signature));
        }

        std::thread::sleep(delay);
        delay = (delay * 2).min(max_delay);
    }
}

fn confirm() -> Result<(), MsigError> {
    eprint!("Confirm? [y/N] ");
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(MsigError::Io)?;
    match input.trim().to_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => Err(MsigError::Cancelled),
    }
}

fn display_signer(signer: &dyn Signer) {
    if signer.payer() == signer.pubkey() {
        return;
    }
    let title = signer.on_chain().map_or(String::new(), |key| key.title());
    eprintln!(
        "{}",
        format!("  Signing as: {} {title}", signer.pubkey()).trim_end()
    );
    eprintln!("  Fee payer:  {}", signer.payer());
    eprintln!();
}

/// Names an empty fee payer, which the runtime's errors do not.
fn explain_failure(rpc: &dyn RpcProvider, signer: &dyn Signer, err: &serde_json::Value) -> String {
    const LOW_BALANCE: u64 = 10_000_000;
    let reason = format!("simulation error: {err}");
    let payer = signer.payer();
    if payer == signer.pubkey() {
        return reason;
    }
    match rpc.get_account_info(&payer.to_string()) {
        Ok(account) if account.as_ref().map_or(0, |a| a.lamports) < LOW_BALANCE => {
            format!("{reason}. Your fee payer is low on SOL. Send some to {payer}")
        }
        _ => reason,
    }
}

fn build_summary(
    description: &str,
    ixs: &[Instruction],
    review_ixs: &[Instruction],
    estimated_fee: u64,
    truncate: bool,
) -> TransactionSummary {
    let instructions = ixs
        .iter()
        .map(|ix| build_instruction_display(ix, truncate))
        .collect();
    let review_instructions = review_ixs
        .iter()
        .map(|ix| build_instruction_display(ix, truncate))
        .collect();

    TransactionSummary {
        description: description.to_string(),
        instructions,
        review_instructions,
        estimated_fee,
    }
}

fn display_summary(summary: &TransactionSummary) {
    eprintln!();
    eprintln!("  {}", summary.description);
    eprintln!();

    if summary.review_instructions.is_empty() {
        for (i, ix) in summary.instructions.iter().enumerate() {
            display_instruction("Instruction", i, ix);
        }
    } else {
        eprintln!("  Vault instructions:");
        for (i, ix) in summary.review_instructions.iter().enumerate() {
            display_instruction("Inner instruction", i, ix);
        }
        eprintln!(
            "  Squads wrapper: {} setup instruction(s)",
            summary.instructions.len()
        );
    }
    eprintln!("  Estimated fee: {} lamports", summary.estimated_fee);
    eprintln!();
}

fn display_instruction(prefix: &str, index: usize, ix: &InstructionDisplay) {
    let decoded_str = ix.decoded.as_deref().unwrap_or("unknown");
    eprintln!(
        "    {} {}: {} (program {}, {} accounts, {} bytes data)",
        prefix,
        index + 1,
        decoded_str,
        ix.program,
        ix.accounts_count,
        ix.data_len
    );
}

fn display_message_hash(message: &[u8]) {
    eprintln!("  Message Hash: {}", message_hash_base58(message));
    eprintln!("  Ledger blind signing should show this same Message Hash.");
    eprintln!();
}

fn build_instruction_display(ix: &Instruction, truncate: bool) -> InstructionDisplay {
    InstructionDisplay {
        program: identify_program(&ix.program_id, truncate),
        accounts_count: ix.accounts.len(),
        data_len: ix.data.len(),
        decoded: decode_instruction_name(ix),
    }
}

fn decode_instruction_name(ix: &Instruction) -> Option<String> {
    decode_known_program_instruction(ix).or_else(|| decode_squads_instruction_name(&ix.data))
}

fn decode_squads_instruction_name(data: &[u8]) -> Option<String> {
    if data.len() < 8 {
        return None;
    }
    let mut disc = [0u8; 8];
    disc.copy_from_slice(&data[..8]);
    match disc {
        [0x90, 0x25, 0xa4, 0x88, 0xbc, 0xd8, 0x2a, 0xf8] => Some("proposal_approve".into()),
        [0xf3, 0x3e, 0x86, 0x9c, 0xe6, 0x6a, 0xf6, 0x87] => Some("proposal_reject".into()),
        [0xdc, 0x3c, 0x49, 0xe0, 0x1e, 0x6c, 0x4f, 0x9f] => Some("proposal_create".into()),
        [0x0b, 0x22, 0x5c, 0xf8, 0x9a, 0x1b, 0x33, 0x6a] => Some("proposal_activate".into()),
        [0x30, 0xfa, 0x4e, 0xa8, 0xd0, 0xe2, 0xda, 0xd3] => Some("vault_transaction_create".into()),
        [0x9b, 0xec, 0x57, 0xe4, 0x89, 0x4b, 0x51, 0x27] => {
            Some("config_transaction_create".into())
        }
        [0xc2, 0x08, 0xa1, 0x57, 0x99, 0xa4, 0x19, 0xab] => {
            Some("vault_transaction_execute".into())
        }
        [0x72, 0x92, 0xf4, 0xbd, 0xfc, 0x8c, 0x24, 0x28] => {
            Some("config_transaction_execute".into())
        }
        _ => None,
    }
}

fn decode_known_program_instruction(ix: &Instruction) -> Option<String> {
    match ix.program_id.to_string().as_str() {
        "11111111111111111111111111111111" => decode_system_instruction(ix),
        "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"
        | "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb" => decode_token_instruction(ix),
        "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL" => decode_ata_instruction(ix),
        "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr"
        | "Memo1UhkJRfHyvLMcVucJwxXeuD728EqVDDwQDxFMNo" => decode_memo_instruction(ix),
        _ => None,
    }
}

fn decode_system_instruction(ix: &Instruction) -> Option<String> {
    if ix.data.len() < 4 {
        return None;
    }
    let tag = u32::from_le_bytes(ix.data[0..4].try_into().ok()?);
    match tag {
        2 if ix.data.len() >= 12 => {
            let lamports = u64::from_le_bytes(ix.data[4..12].try_into().ok()?);
            let recipient = ix
                .accounts
                .get(1)
                .map(|meta| meta.pubkey.to_string())
                .unwrap_or_else(|| "(missing recipient)".to_string());
            Some(format!(
                "System transfer {} SOL -> {}",
                crate::output::format_sol(lamports),
                recipient
            ))
        }
        0 => Some("System create account".to_string()),
        1 => Some("System assign".to_string()),
        3 => Some("System create account with seed".to_string()),
        4 => Some("System advance nonce account".to_string()),
        8 => Some("System allocate".to_string()),
        11 => Some("System transfer with seed".to_string()),
        _ => None,
    }
}

fn decode_token_instruction(ix: &Instruction) -> Option<String> {
    let tag = *ix.data.first()?;
    match tag {
        3 if ix.data.len() >= 9 => {
            let amount = u64::from_le_bytes(ix.data[1..9].try_into().ok()?);
            let destination = ix
                .accounts
                .get(1)
                .map(|meta| meta.pubkey.to_string())
                .unwrap_or_else(|| "(missing destination)".to_string());
            Some(format!(
                "Token transfer {amount} raw units -> {destination}"
            ))
        }
        12 if ix.data.len() >= 10 => {
            let amount = u64::from_le_bytes(ix.data[1..9].try_into().ok()?);
            let decimals = ix.data[9];
            Some(format!(
                "Token transfer checked {amount} raw units (decimals {decimals})"
            ))
        }
        4 => Some("Token approve".to_string()),
        7 => Some("Token mint to".to_string()),
        8 => Some("Token burn".to_string()),
        9 => Some("Token close account".to_string()),
        _ => None,
    }
}

fn decode_ata_instruction(ix: &Instruction) -> Option<String> {
    match ix.data.first().copied() {
        None => Some("Create associated token account".to_string()),
        Some(1) => Some("Create associated token account idempotent".to_string()),
        Some(2) => Some("Recover nested associated token account".to_string()),
        _ => None,
    }
}

fn decode_memo_instruction(ix: &Instruction) -> Option<String> {
    match std::str::from_utf8(&ix.data) {
        Ok(memo) if memo.len() <= 80 => Some(format!("Memo \"{memo}\"")),
        Ok(_) => Some(format!("Memo ({} bytes)", ix.data.len())),
        Err(_) => Some(format!("Memo ({} bytes)", ix.data.len())),
    }
}

fn identify_program(program_id: &Pubkey, truncate: bool) -> String {
    match program_id.to_string().as_str() {
        "11111111111111111111111111111111" => "System".to_string(),
        "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA" => "Token".to_string(),
        "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb" => "Token-2022".to_string(),
        "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL" => "ATA".to_string(),
        VECTOR_PROGRAM => "Vector".to_string(),
        "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr" => "Memo".to_string(),
        "Memo1UhkJRfHyvLMcVucJwxXeuD728EqVDDwQDxFMNo" => "Memo".to_string(),
        "ComputeBudget111111111111111111111111111111" => "ComputeBudget".to_string(),
        other => format_addr(other, truncate),
    }
}

/// Serialize inner instructions for vault transaction create.
pub fn serialize_vault_transaction_message(
    ixs: &[Instruction],
    vault: &Pubkey,
) -> Result<Vec<u8>, MsigError> {
    if ixs.len() > MAX_VAULT_MESSAGE_ITEMS {
        return Err(MsigError::Transaction(format!(
            "vault transaction has {} instructions; max supported is {MAX_VAULT_MESSAGE_ITEMS}",
            ixs.len()
        )));
    }

    let mut accounts = Vec::new();
    upsert_account(&mut accounts, *vault, true, true);

    for ix in ixs {
        if ix.accounts.len() > MAX_VAULT_MESSAGE_ITEMS {
            return Err(MsigError::Transaction(format!(
                "vault instruction references {} accounts; max supported is {MAX_VAULT_MESSAGE_ITEMS}",
                ix.accounts.len()
            )));
        }
        if ix.data.len() > MAX_U16_BYTES {
            return Err(MsigError::Transaction(format!(
                "vault instruction data is {} bytes; max supported is {MAX_U16_BYTES}",
                ix.data.len()
            )));
        }
        for meta in &ix.accounts {
            upsert_account(&mut accounts, meta.pubkey, meta.is_signer, meta.is_writable);
        }
        upsert_account(&mut accounts, ix.program_id, false, false);
    }

    let mut signer_writable: Vec<Pubkey> = Vec::new();
    let mut signer_readonly: Vec<Pubkey> = Vec::new();
    let mut nonsigner_writable: Vec<Pubkey> = Vec::new();
    let mut nonsigner_readonly: Vec<Pubkey> = Vec::new();

    for entry in &accounts {
        if entry.key == *vault {
            continue;
        }

        if entry.is_signer && entry.is_writable {
            signer_writable.push(entry.key);
        } else if entry.is_signer {
            signer_readonly.push(entry.key);
        } else if entry.is_writable {
            nonsigner_writable.push(entry.key);
        } else {
            nonsigner_readonly.push(entry.key);
        }
    }

    signer_writable.sort_unstable();
    signer_readonly.sort_unstable();
    nonsigner_writable.sort_unstable();
    nonsigner_readonly.sort_unstable();

    let mut keys: Vec<Pubkey> = Vec::new();
    keys.push(*vault);
    keys.extend_from_slice(&signer_writable);
    keys.extend_from_slice(&signer_readonly);
    keys.extend_from_slice(&nonsigner_writable);
    keys.extend_from_slice(&nonsigner_readonly);

    if keys.len() > MAX_VAULT_MESSAGE_ITEMS {
        return Err(MsigError::Transaction(format!(
            "vault transaction references {} account keys; max supported is {MAX_VAULT_MESSAGE_ITEMS}",
            keys.len()
        )));
    }

    let num_signers = checked_u8_len(
        1 + signer_writable.len() + signer_readonly.len(),
        "vault signer count",
    )?;
    let num_writable_signers =
        checked_u8_len(1 + signer_writable.len(), "vault writable signer count")?;
    let num_writable_non_signers =
        checked_u8_len(nonsigner_writable.len(), "vault writable non-signer count")?;

    let mut buf = vec![num_signers, num_writable_signers, num_writable_non_signers];

    // Account keys: u8 length prefix (not u32 — custom Squads format, not standard Borsh)
    buf.push(checked_u8_len(keys.len(), "vault account keys")?);
    for key in &keys {
        buf.extend_from_slice(key.as_ref());
    }

    let key_map: std::collections::HashMap<Pubkey, u8> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| (*k, i as u8))
        .collect();

    // Instructions: u8 length prefix
    buf.push(checked_u8_len(ixs.len(), "vault instructions")?);
    for ix in ixs {
        let program_id_index = key_map
            .get(&ix.program_id)
            .copied()
            .ok_or_else(|| MsigError::Transaction("vault program id missing from keys".into()))?;
        buf.push(program_id_index);
        let account_indexes: Vec<u8> = ix
            .accounts
            .iter()
            .map(|meta| {
                key_map.get(&meta.pubkey).copied().ok_or_else(|| {
                    MsigError::Transaction("vault instruction account missing from keys".into())
                })
            })
            .collect::<Result<_, _>>()?;
        // account_indexes: u8 length prefix
        buf.push(checked_u8_len(
            account_indexes.len(),
            "vault instruction accounts",
        )?);
        buf.extend_from_slice(&account_indexes);
        // data: u16 LE length prefix
        buf.extend_from_slice(
            &checked_u16_len(ix.data.len(), "vault instruction data")?.to_le_bytes(),
        );
        buf.extend_from_slice(&ix.data);
    }

    // address_table_lookups: u8 length prefix (always 0 for now)
    buf.push(0u8);
    Ok(buf)
}

// Re-export for tests
#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::instruction::AccountMeta;

    fn compact_to_vec(value: u16) -> Vec<u8> {
        let (buf, len) = encode_compact_u16(value);
        buf[..len].to_vec()
    }

    #[test]
    fn compact_u16_zero() {
        assert_eq!(compact_to_vec(0), vec![0]);
    }

    #[test]
    fn compact_u16_small() {
        assert_eq!(compact_to_vec(127), vec![127]);
    }

    #[test]
    fn compact_u16_two_bytes() {
        assert_eq!(compact_to_vec(128), vec![0x80, 0x01]);
    }

    #[test]
    fn decode_instruction_names() {
        assert_eq!(
            decode_squads_instruction_name(
                &[0x90, 0x25, 0xa4, 0x88, 0xbc, 0xd8, 0x2a, 0xf8, 0x00,]
            ),
            Some("proposal_approve".into())
        );
        assert_eq!(decode_squads_instruction_name(&[0x00; 4]), None);
    }

    #[test]
    fn build_summary_prefers_review_instructions() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let system_program = solana_pubkey::pubkey!("11111111111111111111111111111111");
        let mut transfer_data = Vec::new();
        transfer_data.extend_from_slice(&2u32.to_le_bytes());
        transfer_data.extend_from_slice(&1_000_000_000u64.to_le_bytes());
        let inner = Instruction {
            program_id: system_program,
            accounts: vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(recipient, false),
            ],
            data: transfer_data,
        };
        let outer = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![],
            data: vec![0x30, 0xfa, 0x4e, 0xa8, 0xd0, 0xe2, 0xda, 0xd3],
        };
        let summary = build_summary("review", &[outer], &[inner], 1_000, true);

        assert_eq!(summary.instructions.len(), 1);
        assert_eq!(summary.review_instructions.len(), 1);
        let expected = format!("System transfer 1 SOL -> {recipient}");
        assert_eq!(
            summary.review_instructions[0].decoded.as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn build_message_basic() {
        let payer = Pubkey::new_unique();
        let program_id = Pubkey::new_unique();
        let blockhash = [0u8; 32];
        let ix = Instruction {
            program_id,
            accounts: vec![],
            data: vec![1, 2, 3],
        };
        let msg = build_message(&[ix], &payer, &blockhash).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(msg[0], 1); // 1 required signature
        assert_eq!(msg[3], 2); // 2 accounts
    }

    #[test]
    fn build_message_matches_simple_reference_vector() {
        let payer = Pubkey::from([1u8; 32]);
        let writable_account = Pubkey::from([2u8; 32]);
        let readonly_account = Pubkey::from([3u8; 32]);
        let program_id = Pubkey::from([4u8; 32]);
        let blockhash = [9u8; 32];
        let ix = Instruction {
            program_id,
            accounts: vec![
                crate::infra::instruction::AccountMeta::new(writable_account, false),
                crate::infra::instruction::AccountMeta::new_readonly(readonly_account, false),
            ],
            data: vec![0xaa, 0xbb],
        };

        let msg = build_message(&[ix], &payer, &blockhash).unwrap_or_else(|e| panic!("{e}"));
        let mut expected = vec![1, 0, 2, 4];
        expected.extend_from_slice(&[1u8; 32]);
        expected.extend_from_slice(&[2u8; 32]);
        expected.extend_from_slice(&[3u8; 32]);
        expected.extend_from_slice(&[4u8; 32]);
        expected.extend_from_slice(&[9u8; 32]);
        expected.extend_from_slice(&[1, 3, 2, 1, 2, 2, 0xaa, 0xbb]);

        assert_eq!(msg, expected);
    }

    #[test]
    fn build_message_is_stable_with_duplicate_account_flag_upgrades() {
        let payer = Pubkey::from([1u8; 32]);
        let account = Pubkey::from([2u8; 32]);
        let program_id = Pubkey::from([3u8; 32]);
        let blockhash = [4u8; 32];
        let ix = Instruction {
            program_id,
            accounts: vec![
                crate::infra::instruction::AccountMeta::new_readonly(account, false),
                crate::infra::instruction::AccountMeta::new(account, false),
            ],
            data: vec![],
        };

        let first = build_message(std::slice::from_ref(&ix), &payer, &blockhash)
            .unwrap_or_else(|e| panic!("{e}"));
        let second = build_message(&[ix], &payer, &blockhash).unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(first, second);
        assert_eq!(first[0], 1);
        assert_eq!(first[2], 1);
    }

    #[test]
    fn required_signers_follow_message_header_order() {
        let payer = Pubkey::from([1u8; 32]);
        let extra_signer = Pubkey::from([2u8; 32]);
        let program_id = Pubkey::from([3u8; 32]);
        let blockhash = [4u8; 32];
        let ix = Instruction {
            program_id,
            accounts: vec![crate::infra::instruction::AccountMeta::new_readonly(
                extra_signer,
                true,
            )],
            data: vec![],
        };

        let msg = build_message(&[ix], &payer, &blockhash).unwrap_or_else(|e| panic!("{e}"));
        let signers = required_signers_from_message(&msg).unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(signers, vec![payer, extra_signer]);
    }

    #[test]
    fn compute_unit_padding_uses_integer_ceiling() {
        assert_eq!(padded_compute_unit_limit(0), 10_000);
        assert_eq!(padded_compute_unit_limit(10_001), 11_002);
        assert_eq!(padded_compute_unit_limit(u64::MAX), u32::MAX);
    }

    #[test]
    fn vault_message_rejects_too_many_keys_before_truncation() {
        let vault = Pubkey::from([1u8; 32]);
        let program_id = Pubkey::from([2u8; 32]);
        let accounts = (0..=MAX_VAULT_MESSAGE_ITEMS)
            .map(|i| {
                let mut bytes = [0u8; 32];
                bytes[0] = 3;
                bytes[31] = i as u8;
                crate::infra::instruction::AccountMeta::new(Pubkey::from(bytes), false)
            })
            .collect();
        let ix = Instruction {
            program_id,
            accounts,
            data: vec![],
        };

        let result = serialize_vault_transaction_message(&[ix], &vault);
        assert!(matches!(result, Err(MsigError::Transaction(_))));
    }
}
