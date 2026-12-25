#!/usr/bin/env bash
# Runs msig with post-quantum keys against a local validator that has mainnet's
# Squads program and Vector's programs. Needs solana-test-validator 4.3 or later,
# curl, and jq.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
vector_rev="07d7ca379268e9fad099725ae10c0f5ec957e1af"
port="${MSIG_E2E_PORT:-18899}"
work="$(mktemp -d)"
validator=""
cleanup() {
  if [[ -n "${validator}" ]]; then
    kill "${validator}" 2>/dev/null || true
    wait "${validator}" 2>/dev/null || true
  fi
  rm -rf "${work}"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# program <name> <address> <path in the vector repo> <sha256>
programs=()
program() {
  curl -fsSL "https://raw.githubusercontent.com/blueshift-gg/vector/${vector_rev}/$3" -o "${work}/$1.so"
  echo "$4  ${work}/$1.so" | shasum -a 256 -c - >/dev/null || fail "$1.so has another checksum"
  programs+=(--bpf-program "$2" "${work}/$1.so")
}
program vector vector6ET6FCE7SuVSX4sySruk7LmVKbgrHKfGZMeny crates/testing/vector.so \
  727f0a8e2b3d0987d0e38057d2b7af2b843efec70d8ed3b2406fa801443a95e8
program mldsa44 MLDSA44TaUaTDm3hyxNPM5JTq4ZnjVLeRKicWeXuWzA tests/verifiers/mldsa44.so \
  71aae14faf8d1207c61f82a08365573ec6f0eed4030f54c902b660c5062fa028
program falcon512 Fa1con512JSkR6QYzxz7Sm3GVs6ETLwoSyexMSrMcHMb tests/verifiers/falcon512.so \
  8976241066e8474415c7547b0d0761735b5ab5a6f4642127f3da416ddcc7e684
program ed25519 ed25519X8gRBz9c7nyELiDri7uNGYUdAVjQTAC1VijG tests/verifiers/ed25519.so \
  3c7051b723ab365484cc50efaeeb6bf4bdbe60cf4aa17fee47e3331c3060467e

cargo build --quiet --locked --manifest-path "${repo_root}/Cargo.toml"
bin="${CARGO_TARGET_DIR:-${repo_root}/target}/debug/msig"

# Squads, its config account, and the treasury that account names.
solana-test-validator --quiet --reset --ledger "${work}/ledger" \
  --rpc-port "${port}" --faucet-port "$((port + 1001))" --gossip-port "$((port - 898))" \
  --dynamic-port-range "$((port - 897))-$((port - 797))" \
  --url mainnet-beta --clone-feature-set \
  --clone-upgradeable-program SQDS4ep65T869zMMBKyuUq6aD6EgTu8psMjkvj52pCf \
  --clone BSTq9w3kZwNwpBXJEvTZz2G9ZTNyKBvoSeXMvwb4cNZr \
  --clone 5DH2e3cJmFpyi6mk65EGFediunm4ui6BiKNUNrhWtD1b \
  "${programs[@]}" >"${work}/validator.log" 2>&1 &
validator=$!
url="http://127.0.0.1:${port}"
for _ in $(seq 60); do
  solana -u "${url}" slot >/dev/null 2>&1 && break
  kill -0 "${validator}" 2>/dev/null || fail "validator stopped: $(tail -5 "${work}/validator.log")"
  sleep 1
done

# The user's own config must not reach the test.
export HOME="${work}/home" XDG_CONFIG_HOME="${work}/home/.config" MSIG_CLUSTER="${url}"
unset MSIG_KEYPAIR MSIG_FEE_PAYER MSIG_MULTISIG MSIG_PROGRAM_ID MSIG_PRIORITY_FEE
mkdir -p "${HOME}"
cd "${work}"

new_key() { solana-keygen new --no-bip39-passphrase --silent --outfile "$1" >/dev/null; }
new_key admin.json
new_key payer.json
recipient="$(new_key recipient.json && solana-keygen pubkey recipient.json)"
solana -u "${url}" airdrop 100 "$(solana-keygen pubkey admin.json)" >/dev/null
solana -u "${url}" airdrop 100 "$(solana-keygen pubkey payer.json)" >/dev/null

msig() { "${bin}" --yes "$@"; }
step() { echo "== $*"; }
# refuses <text in the error> <arguments>
refuses() {
  local want="$1" out
  shift
  if out="$(msig "$@" 2>&1)"; then fail "accepted: $*"; fi
  grep -qF -- "${want}" <<<"${out}" || fail "wrong refusal of '$*': ${out}"
}
votes() { msig --output json proposal show "$1" | jq -r '.summary | "\(.status | keys[0]) \(.approved_count)"'; }
# checker <transaction>: the transaction's version, and whether Vector ran in it
checker() {
  curl -s "${url}" -H 'content-type: application/json' -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"getTransaction\",
    \"params\":[\"$1\",{\"commitment\":\"confirmed\",\"maxSupportedTransactionVersion\":1}]}" |
    jq -r '.result | "\(.version) \(.meta.logMessages | any(startswith("Program vector6ET6FCE7SuVSX4sySruk7LmVKbgrHKfGZMeny invoke")))"'
}
lamports() { solana -u "${url}" balance --lamports "$1" | cut -d' ' -f1; }

step "keypair signer: create a multisig"
admin="$(solana-keygen pubkey admin.json)"
MSIG_MULTISIG="$(msig --keypair admin.json --output json multisig create --threshold 1 --members "${admin}" \
  | jq -r .multisig_address)"
export MSIG_MULTISIG

step "a wallet that pays for another signer, in a legacy transaction"
before="$(lamports admin.json)"
MSIG_FEE_PAYER=payer.json msig --keypair admin.json member add "${recipient}" >/dev/null
[[ "$(lamports admin.json)" == "${before}" ]] || fail "the member paid, and not the fee payer"
msig --keypair admin.json --fee-payer payer.json tx export 1 --file legacy.sqds >/dev/null
msig --keypair admin.json tx import legacy.sqds --sign >/dev/null
refuses "Insufficient signatures" tx import legacy.sqds --push
msig --keypair payer.json tx import legacy.sqds --sign --push >/dev/null
[[ "$(votes 1)" == "Approved 1" ]] || fail "the offline vote did not count"

index=1
for scheme in mldsa44 falcon512 vector-ed25519; do
  step "${scheme}: create a key offline, and add it as a member"
  [[ "$(msig --fee-payer payer.json --output json --dry-run key create --outfile "${scheme}.json" --scheme "${scheme}" \
    | jq .dry_run)" == true ]] || fail "a dry run is not reported as JSON"
  [[ ! -e "${scheme}.json" ]] || fail "a dry run wrote a key"
  member="$(MSIG_CLUSTER=http://127.0.0.1:1 msig --fee-payer payer.json --output json \
    key create --outfile "${scheme}.json" --scheme "${scheme}" | jq -r .address)"
  refuses "refusing to overwrite ${scheme}.json without --force" key create --outfile "${scheme}.json"

  index=$((index + 1))
  msig --keypair admin.json member add "${member}" >/dev/null
  msig --keypair admin.json proposal approve "${index}" >/dev/null
  msig --keypair admin.json proposal execute "${index}" >/dev/null
done
export MSIG_FEE_PAYER=payer.json

[[ "$(NO_COLOR=1 msig --output table member list | grep -c "ML-DSA-44\|FALCON-512\|ED25519")" == 0 ]] \
  || fail "a key is registered before it was used"

step "keypair signer: require three signatures"
index=$((index + 1))
msig --keypair admin.json multisig set-threshold 3 >/dev/null
before="$(lamports payer.json)"
shown="$(NO_COLOR=1 msig --output table --keypair admin.json --priority-fee 1000000 \
  proposal approve "${index}" 2>&1 >/dev/null | sed -n 's/.*Estimated fee: \([0-9]*\) lamports/\1/p')"
[[ "$((before - $(lamports payer.json)))" == "${shown}" ]] || fail "the legacy fee shown was ${shown}"
msig --keypair admin.json proposal execute "${index}" >/dev/null
vault="$(msig --output json multisig info | jq -r .vault_address)"
solana -u "${url}" airdrop 10 "${vault}" >/dev/null

paid=0
for scheme in mldsa44 falcon512 vector-ed25519; do
  step "${scheme}: propose, approve with all three, and execute"
  index=$((index + 1))
  if [[ "${scheme}" == mldsa44 ]]; then
    first=(--output table --keypair "${scheme}.json" transfer sol 1.5 "${recipient}")
    solana-keygen new --no-bip39-passphrase --silent --outfile poor.json >/dev/null
    refuses "SOL more. Send it to $(solana-keygen pubkey poor.json)" --fee-payer poor.json "${first[@]}"
    refuses "only once it is registered" --dry-run "${first[@]}"
    out="$("${bin}" "${first[@]}" <<<n 2>&1)" && fail "registered without confirmation"
    grep -q "costs .* SOL of rent, once" <<<"${out}" || fail "the confirmation does not name the rent: ${out}"
    grep -q "Estimated fee: 5000 lamports" <<<"${out}" || fail "the confirmation does not name the fee: ${out}"
    "${bin}" --output json "${first[@]}" </dev/null >/dev/null 2>&1 && fail "registered without confirmation, as JSON"
    [[ -z "$(solana -u "${url}" account "$(jq -r .address mldsa44.json)" 2>/dev/null)" ]] || fail "the key was registered without confirmation"
  fi
  msig --keypair "${scheme}.json" transfer sol 1.5 "${recipient}" >/dev/null
  msig --keypair "${scheme}.json" --dry-run proposal approve "${index}" >/dev/null 2>&1
  [[ "$(votes "${index}")" == "Active 0" ]] || fail "a dry run voted"
  msig --keypair falcon512.json proposal approve "${index}" >/dev/null
  before="$(lamports payer.json)"
  shown="$(NO_COLOR=1 msig --output table --keypair mldsa44.json --priority-fee 1000000 \
    proposal approve "${index}" 2>&1 >/dev/null | sed -n 's/.*Estimated fee: \([0-9]*\) lamports/\1/p')"
  [[ "$((before - $(lamports payer.json)))" == "${shown}" ]] || fail "the fee shown was ${shown}"
  [[ "$(votes "${index}")" == "Active 2" ]] || fail "two votes made proposal ${index} $(votes "${index}")"
  refuses "must be 'Approved'" --keypair "${scheme}.json" proposal execute "${index}"
  msig --keypair vector-ed25519.json proposal approve "${index}" >/dev/null
  [[ "$(msig --output json --keypair "${scheme}.json" proposal simulate "${index}" | jq .ok)" == true ]] \
    || fail "the simulation of proposal ${index} failed"
  msig --keypair "${scheme}.json" proposal execute "${index}" >/dev/null
  paid=$((paid + 1500000000))
  [[ "$(lamports "${recipient}")" == "${paid}" ]] || fail "the recipient has $(lamports "${recipient}"), not ${paid}"
done

[[ "$(NO_COLOR=1 msig --output table member list | grep -c "ML-DSA-44\|FALCON-512\|ED25519")" == 3 ]] \
  || fail "the members do not name their schemes"
refuses "can't sign offline" --keypair mldsa44.json tx export "${index}" --file no.sqds

step "a new user: a wallet, and a post-quantum key that it pays for"
unset MSIG_FEE_PAYER MSIG_MULTISIG
export HOME="${work}/new-user" XDG_CONFIG_HOME="${work}/new-user/.config"
key="${HOME}/.config/msig/key.json"
mkdir -p "${HOME}"
refuses "no signer available" multisig create --threshold 1 --members "${admin}"
phrase="$(MSIG_CLUSTER=http://127.0.0.1:1 msig --output table key create | sed -n 's/^Recovery phrase: //p')"
wallet="$(solana-keygen pubkey)"
refuses "you already have a key in ${HOME}/.config/solana/id.json. msig signs with it by default" key create
refuses "Make another with --outfile" key create --force
if command -v expect >/dev/null; then
  PHRASE="${phrase}" expect >/dev/null <<'EOF' || fail "solana-keygen cannot recover the wallet"
set timeout 30
spawn solana-keygen recover --outfile recovered.json
expect "seed phrase:" { send "$env(PHRASE)\r" }
expect "passphrase" { send "\r" }
expect "(y/n)" { send "y\r" }
expect eof
exit [lindex [wait] 3]
EOF
  [[ "$(solana-keygen pubkey recovered.json)" == "${wallet}" ]] || fail "the phrase recovers another wallet"
fi
solana -u "${url}" airdrop 100 "${wallet}" >/dev/null
MSIG_MULTISIG="$(msig --output json multisig create --threshold 1 --members "${wallet}" | jq -r .multisig_address)"
export MSIG_MULTISIG
created="$(msig --output json key create --scheme mldsa44)"
[[ "$(jq -r .fee_payer <<<"${created}")" == "${wallet}" ]] || fail "another wallet pays for the key"
[[ "$(msig --output json config show | jq -r .keypair)" == */new-user/.config/solana/id.json ]] || fail "the key replaced the wallet"
msig member add "$(jq -r .address <<<"${created}")" >/dev/null
vote="$(msig --output json proposal approve 1 | jq -r .signature)"
[[ "$(checker "${vote}")" == "legacy false" ]] || fail "a wallet's vote is not an ordinary transaction"
msig proposal execute 1 >/dev/null
msig config set keypair "${key}" >/dev/null
msig transfer sol 1 "${recipient}" >/dev/null || fail "the key cannot propose"
vote="$(msig --output json proposal approve 2 | jq -r .signature)"
[[ "$(checker "${vote}")" == "1 true" ]] || fail "Vector did not check the key's vote"
msig config set keypair "${HOME}/.config/solana/id.json" >/dev/null
msig transfer sol 1 "${recipient}" >/dev/null
msig key create --scheme falcon512 --outfile "${key}" --force >/dev/null
[[ "$(jq -r .address "${key}")" != "$(jq -r .address <<<"${created}")" ]] || fail "--force kept the old key"

export HOME="${work}/solana-user" XDG_CONFIG_HOME="${work}/solana-user/.config"
mkdir -p "${HOME}"
solana-keygen new --no-bip39-passphrase --silent >/dev/null
solana -u "${url}" airdrop 1 >/dev/null
msig multisig create --threshold 1 --members "$(solana-keygen pubkey)" >/dev/null || fail "the Solana CLI's wallet is not the default"
msig key create --scheme falcon512 >/dev/null
[[ "$(msig --output json config show | jq -r .keypair)" == "${HOME}/.config/solana/id.json" ]] || fail "a new key replaced the Solana CLI's wallet"

export HOME="${work}/pq-user" XDG_CONFIG_HOME="${work}/pq-user/.config"
mkdir -p "${HOME}"
refuses "needs a fee payer. Run 'msig key create'" --keypair "${work}/mldsa44.json" proposal approve 1
payer="$(msig --output json key create --scheme mldsa44 2>phrase.log | jq -r .fee_payer)"
! grep -q "Recovery phrase:" phrase.log || fail "a recovery phrase went to a log"
msig --output json key create --outfile shown.json --show-phrase 2>&1 >/dev/null | grep -q "Recovery phrase:" \
  || fail "--show-phrase did not show the phrase"
[[ "$(solana-keygen pubkey)" == "${payer}" ]] || fail "it did not create a wallet to pay for the key"
solana -u "${url}" airdrop 100 "${payer}" >/dev/null
member="$(jq -r .address "${HOME}/.config/msig/key.json")"
MSIG_MULTISIG="$(msig --output json multisig create --threshold 1 --members "${member}" | jq -r .multisig_address)"
export MSIG_MULTISIG
msig transfer sol 1 "${recipient}" >/dev/null || fail "the first key is not the default"
vote="$(msig --output json proposal approve 1 | jq -r .signature)"
[[ "$(checker "${vote}")" == "1 true" ]] || fail "Vector did not check the default key's vote"

export HOME="${work}/payer-user" XDG_CONFIG_HOME="${work}/payer-user/.config"
mkdir -p "${HOME}"
msig --fee-payer payer.json key create --scheme falcon512 >/dev/null
[[ "$(msig --output json config show | jq -r .fee_payer)" == */payer.json ]] || fail "it forgot who pays for the key"

step "refusals"
unset MSIG_FEE_PAYER
echo 'default.fee_payer = "payer.json"' >.msig.toml
refuses "refusing to auto-load default.fee_payer" config show
rm .msig.toml
refuses "can't pay fees" --keypair mldsa44.json --fee-payer falcon512.json proposal approve 1
refuses "can't pay fees" --fee-payer mldsa44.json key create --outfile other.json --scheme falcon512
[[ ! -e other.json ]] || fail "it made a key that nothing can pay for"
refuses "is the wallet that pays the fees" --fee-payer payer.json key create --scheme falcon512 --outfile payer.json --force
solana-keygen pubkey payer.json >/dev/null || fail "--force replaced the wallet that pays"
[[ "$(msig --fee-payer missing.json --output json config preflight | jq .summary.ready)" == false ]] \
  || fail "preflight is ready without its fee payer"
[[ "$(HOME="${work}/nobody" XDG_CONFIG_HOME="${work}/nobody/.config" msig --keypair mldsa44.json --output json config preflight | jq .summary.ready)" == false ]] \
  || fail "preflight is ready with a post-quantum key that nothing pays for"
[[ "$(msig --keypair mldsa44.json --fee-payer payer.json --output json config preflight | jq .summary.ready)" == true ]] \
  || fail "preflight is not ready with a post-quantum key and its fee payer"
made=0 racers=()
for _ in 1 2 3 4; do
  msig key create --outfile race.json >/dev/null 2>&1 &
  racers+=($!)
done
for racer in "${racers[@]}"; do wait "${racer}" && made=$((made + 1)); done
[[ "${made}" == 1 ]] || fail "${made} keys were made in race.json"
refuses "invalid --scheme 'rsa'" key create --outfile other.json --scheme rsa
jq -c '.seed[0] = (.seed[0] + 1) % 256' mldsa44.json >damaged.json && chmod 600 damaged.json
refuses "damaged.json is damaged" --keypair damaged.json --fee-payer payer.json proposal approve 1
chmod 644 falcon512.json
refuses "insecure permissions" --keypair falcon512.json --fee-payer payer.json proposal approve 1

echo "Vector end-to-end: passed"
