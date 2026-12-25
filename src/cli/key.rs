use std::path::Path;

use super::{next_verb, parse_value, GlobalOpts};
use crate::error::{MsigError, OutputMode};
use crate::infra::config::file::{save_config_value, solana_keypair_path, user_config_path};
use crate::infra::signer::keypair::{create_wallet, KeypairSigner};
use crate::infra::signer::vector::{Scheme, VectorSigner};
use crate::infra::signer::{resolve_fee_payer, Save, Signer};

const USAGE: &str =
    "Usage: msig key create [--scheme <SCHEME>] [--outfile <FILE>] [--force] [--show-phrase]";

pub fn run(globals: GlobalOpts, mut parser: lexopt::Parser) -> Result<(), MsigError> {
    let verb = next_verb(&mut parser, "key")?;
    match verb.as_str() {
        "create" => cmd_create(globals, &mut parser),
        other => Err(MsigError::Usage(format!("unknown key command: '{other}'"))),
    }
}

fn cmd_create(globals: GlobalOpts, parser: &mut lexopt::Parser) -> Result<(), MsigError> {
    use lexopt::Arg::*;
    let mut outfile: Option<String> = None;
    let mut scheme: Option<Scheme> = None;
    let mut force = false;
    let mut show_phrase = false;
    while let Some(arg) = parser.next().map_err(|e| MsigError::Usage(e.to_string()))? {
        match arg {
            Long("scheme") => scheme = parse_scheme(&parse_value(parser, "--scheme")?)?,
            Short('o') | Long("outfile") => outfile = Some(parse_value(parser, "--outfile")?),
            Short('f') | Long("force") => force = true,
            Long("show-phrase") => show_phrase = true,
            Short('h') | Long("help") => {
                super::help::print_resource_help("key");
                return Ok(());
            }
            _ => return Err(MsigError::Usage(USAGE.into())),
        }
    }
    let cfg = super::load_config_only(&globals)?;
    let wallet = solana_keypair_path().map(|path| path.display().to_string());
    let default = match scheme {
        None => wallet.clone(),
        Some(_) => {
            user_config_path().map(|config| config.with_file_name("key.json").display().to_string())
        }
    };
    let file = outfile
        .clone()
        .or(default)
        .ok_or_else(|| MsigError::Usage(USAGE.into()))?;
    let path = Path::new(&file);
    let exists = path.symlink_metadata().is_ok();
    if exists && outfile.is_none() {
        let current = cfg.keypair.as_deref().map(absolute);
        let hint = if current == Some(absolute(&file)) {
            "msig signs with it by default".into()
        } else {
            format!("Sign with it: msig config set keypair {file}")
        };
        return Err(MsigError::Usage(format!(
            "you already have a key in {file}. {hint}. Make another with --outfile <FILE>"
        )));
    }
    if exists && !force {
        return Err(MsigError::Usage(format!(
            "refusing to overwrite {file} without --force"
        )));
    }
    let json = crate::output::detect_output_mode(globals.output.as_deref()) == OutputMode::Json;
    if globals.dry_run {
        if json {
            crate::output::json::print_json(&serde_json::json!({
                "dry_run": true,
                "key_file": file,
            }));
        } else {
            println!("Dry run: nothing was saved.");
        }
        return Ok(());
    }

    let pays = cfg.fee_payer.clone().or(wallet.clone());
    if scheme.is_some() && pays.as_deref().map(absolute) == Some(absolute(&file)) {
        return Err(MsigError::Usage(format!(
            "{file} is the wallet that pays the fees, and a post-quantum key can't. Choose another --outfile"
        )));
    }
    let fee_payer = match (scheme, &cfg.fee_payer, wallet) {
        (None, _, _) => None,
        (Some(_), Some(payer), _) => Some(resolve_fee_payer(payer)?.pubkey()),
        (Some(_), None, Some(wallet)) if Path::new(&wallet).exists() => {
            Some(KeypairSigner::from_file(&wallet)?.pubkey())
        }
        (Some(_), None, Some(wallet)) => {
            let (address, phrase) = create_wallet(&wallet, Save::New)?;
            if !json {
                println!("Created a Solana wallet in {wallet}, to pay fees");
            }
            print_phrase(&phrase, json, show_phrase);
            Some(address)
        }
        (Some(_), None, None) => return Err(MsigError::Usage(USAGE.into())),
    };

    // `exists` is true only with --force.
    let save = if exists { Save::Replace } else { Save::New };
    let (address, phrase) = match scheme {
        None => create_wallet(&file, save).map(|(address, phrase)| (address, Some(phrase)))?,
        Some(scheme) => (VectorSigner::create(scheme, &file, save)?.pubkey(), None),
    };
    let key_file = absolute(&file);
    // Before anything else can fail: the phrase cannot be shown again.
    if !json {
        let title = scheme.map_or("Solana wallet".into(), Scheme::title);
        println!("Created a {title} in {key_file}");
    }
    match &phrase {
        Some(phrase) => print_phrase(phrase, json, show_phrase),
        None if !json => println!("There is no recovery phrase, so keep a backup of that file.\n"),
        None => {}
    }
    let named_payer = globals.fee_payer.as_deref().filter(|_| scheme.is_some());
    let settings: Vec<_> = [("keypair", Some(&*file)), ("fee_payer", named_payer)]
        .into_iter()
        .filter_map(|(name, value)| Some((name, absolute(value?))))
        .collect();
    let is_first = outfile.is_none() && cfg.keypair.is_none();
    if is_first {
        for (name, value) in &settings {
            save_config_value(name, value)?;
        }
    }

    if json {
        crate::output::json::print_json(&serde_json::json!({
            "address": address.to_string(),
            "key_file": key_file,
            "fee_payer": fee_payer.unwrap_or(address).to_string(),
        }));
        return Ok(());
    }
    match (scheme, fee_payer) {
        (Some(scheme), Some(fee_payer)) => {
            println!("Address:    {address}");
            println!("Fee payer:  {fee_payer}");
            println!();
            println!("The first time this key signs, msig registers it on-chain.");
            println!(
                "The fee payer pays for that, so it needs about {} SOL.",
                scheme.suggested_balance()
            );
        }
        _ => println!("Address: {address}"),
    }
    println!();
    println!("To use it in a multisig, create one with it or add it to yours:");
    println!("  msig multisig create --threshold 1 --members {address}");
    println!("  msig member add {address}");
    println!();
    match cfg.keypair {
        Some(current) if absolute(&current) != key_file => {
            println!("msig signs with {current} by default. To switch to this key:");
        }
        None if !is_first => println!("To sign with it by default:"),
        _ => {
            println!("msig will sign with it by default.");
            return Ok(());
        }
    }
    for (name, value) in &settings {
        println!("  msig config set {name} {value}");
    }
    Ok(())
}

/// Leaves a Ledger URL as it is.
fn absolute(file: &str) -> String {
    Path::new(file)
        .canonicalize()
        .map_or(file.to_string(), |path| path.display().to_string())
}

/// `None` is an ordinary Solana wallet.
fn parse_scheme(value: &str) -> Result<Option<Scheme>, MsigError> {
    match value {
        "ed25519" => Ok(None),
        "mldsa44" => Ok(Some(Scheme::MlDsa44)),
        "falcon512" => Ok(Some(Scheme::Falcon512)),
        "vector-ed25519" => Ok(Some(Scheme::Ed25519)),
        _ => Err(MsigError::Usage(format!(
            "invalid --scheme '{value}'. Use ed25519, mldsa44, falcon512, or vector-ed25519"
        ))),
    }
}

/// Shown only once. Beside JSON it goes to stderr, and only to a terminal or with
/// `--show-phrase`: a job that keeps its logs would keep the wallet with them.
fn print_phrase(phrase: &str, json: bool, show: bool) {
    use std::io::IsTerminal;
    const KEEP: &str = "Write it down and keep it secret: it restores this wallet.";
    if !json {
        println!("Recovery phrase: {phrase}\n{KEEP}\n");
    } else if show || std::io::stderr().is_terminal() {
        eprintln!("Recovery phrase: {phrase}\n{KEEP}\n");
    } else {
        eprintln!("The recovery phrase is not shown, since this is not a terminal. Keep a backup of the key file, or ask for the phrase with --show-phrase.\n");
    }
}
