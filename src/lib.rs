use anyhow::{Context, Result};
use bech32::{Bech32, Hrp};
use clap::Parser;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod auth;
mod backend;
mod client;
mod metrics;
mod proto;
mod relayer;
mod scanner;

pub(crate) use auth::{parse_endpoint_specs, redact_endpoint_specs, AuthToken, EndpointSpec};

// Re-export public types from modules
pub use backend::{
    oldest_pending_request_age_seconds, Backend, BackendConfig, BackendState,
    PendingRequestMetricsSnapshot,
};
pub use metrics::{init_metrics_exporter, metrics_enabled, render_metrics};
pub use relayer::{
    balances_equal, parse_metric_amount, retirement_reason, retry_delay, Relayer, RelayerConfig,
    RetireReason,
};
pub use scanner::{extract_deposits, Deposit};

/// Forwarding relayer CLI
#[derive(Parser, Debug)]
#[command(author, version, about = "Celestia forwarding relayer", long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

/// CLI commands
#[derive(Parser, Debug)]
pub enum Command {
    /// Run the relayer
    Relayer(RelayerConfig),
    /// Run the backend server
    Backend(BackendConfig),
    /// Derive a forwarding address
    DeriveAddress {
        /// Destination domain (e.g., 1234 for Anvil)
        #[arg(long)]
        dest_domain: u32,
        /// Destination recipient address (32-byte hex, e.g., 0x000000000000000000000000f39Fd6e51aad88F6F4ce6aB8827279cffFb92266)
        #[arg(long)]
        dest_recipient: String,
        /// Token ID (hex-encoded, e.g., 0x00000000000000000000000031b5234A896FbC4b3e2F7237592D054716762131)
        #[arg(long)]
        token_id: String,
        /// Optional post-dispatch hook to bind the address to (hex-encoded)
        #[arg(long)]
        custom_hook_id: Option<String>,
        /// Optional hook metadata to bind the address to (hex-encoded)
        #[arg(long)]
        custom_hook_metadata: Option<String>,
    },
    /// Derive a private key from a mnemonic
    DerivePrivateKey {
        /// BIP39 mnemonic phrase
        #[arg(long)]
        mnemonic: String,
    },
}

/// Post-dispatch hooks a forwarding request may bind to, besides the mailbox default.
///
/// The relayer (signer) pays whatever the bound hook quotes, and anyone can create an IGP
/// and set its gas price at will. Accepting arbitrary hooks therefore lets anyone drain the
/// relayer key. Only the canonical IGP (the mailbox default hook) is permitted.
pub const ALLOWED_CUSTOM_HOOK_IDS: &[&str] =
    &["0x726f757465725f706f73745f6469737061746368000000040000000000000001"];

/// Warp tokens a forwarding request may use: only the canonical TIA collateral token, which
/// lives on the canonical mailbox. Mailboxes and tokens are permissionless to create, and the
/// IGP fee is charged through the token's own mailbox hooks and router gas, so any other token
/// would let its creator set the price the relayer pays.
pub const ALLOWED_TOKEN_IDS: &[&str] =
    &["0x726f757465725f61707000000000000000000000000000010000000000000009"];

/// Returns true if forwarding `token_id` is permitted.
pub fn is_token_allowed(token_id: &str) -> bool {
    let token = token_id.trim().trim_start_matches("0x");
    ALLOWED_TOKEN_IDS
        .iter()
        .any(|allowed| allowed.trim_start_matches("0x").eq_ignore_ascii_case(token))
}

/// Returns true if forwarding through `hook_id` is permitted. Unset, empty and the zero
/// address all select the mailbox default hook and are always allowed.
pub fn is_hook_allowed(hook_id: Option<&str>) -> bool {
    let Some(hook) = hook_id.map(str::trim).filter(|h| !h.is_empty()) else {
        return true;
    };
    let hook = hook.trim_start_matches("0x").to_ascii_lowercase();
    if hook.chars().all(|c| c == '0') {
        return true;
    }
    ALLOWED_CUSTOM_HOOK_IDS
        .iter()
        .any(|allowed| allowed.trim_start_matches("0x").eq_ignore_ascii_case(&hook))
}

/// Forwarding request from backend API
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForwardingRequest {
    pub forward_addr: String,
    pub dest_domain: u32,
    pub dest_recipient: String,
    pub token_id: String,
    /// Post-dispatch hook this address is bound to; the forward must carry the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_hook_id: Option<String>,
    /// Hook metadata this address is bound to, committed alongside custom_hook_id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_hook_metadata: Option<String>,
    pub created_at: String,
}

/// Request body for creating a new forwarding request
#[derive(Debug, Serialize, Deserialize)]
pub struct CreateForwardingRequest {
    pub forward_addr: String,
    pub dest_domain: u32,
    pub dest_recipient: String,
    pub token_id: String,
    /// Optional post-dispatch hook the address was derived with. Omit for the mailbox default.
    #[serde(default)]
    pub custom_hook_id: Option<String>,
    /// Optional hook metadata the address was derived with. Committed alongside the hook.
    #[serde(default)]
    pub custom_hook_metadata: Option<String>,
}

/// Token balance
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balance {
    pub denom: String,
    pub amount: String,
}

/// Derive a Celestia account address from a secp256k1 private key hex string.
pub fn derive_relayer_address_from_private_key_hex(private_key_hex: &str) -> Result<String> {
    use cosmrs::crypto::secp256k1::SigningKey;

    let private_key_hex = private_key_hex.trim().trim_start_matches("0x");
    let private_key = hex::decode(private_key_hex).context("Invalid private key hex")?;
    let signing_key = SigningKey::from_slice(&private_key)
        .map_err(|e| anyhow::anyhow!("Invalid secp256k1 private key: {}", e))?;
    let address = signing_key
        .public_key()
        .account_id("celestia")
        .map_err(|e| anyhow::anyhow!("Failed to derive address: {}", e))?;
    Ok(address.to_string())
}

/// Derive a secp256k1 private key from a BIP39 mnemonic using standard Cosmos derivation path.
/// Returns the private key as a hex string.
pub fn derive_private_key_from_mnemonic(mnemonic: &str) -> Result<String> {
    use cosmrs::bip32::{DerivationPath, XPrv};

    // Parse the mnemonic and convert to seed
    let mnemonic_parsed =
        bip39::Mnemonic::parse(mnemonic).map_err(|e| anyhow::anyhow!("Invalid mnemonic: {}", e))?;
    let seed = mnemonic_parsed.to_seed("");

    // Standard Cosmos HD path: m/44'/118'/0'/0/0
    let path: DerivationPath = "m/44'/118'/0'/0/0"
        .parse()
        .context("Failed to parse derivation path")?;

    // Derive the extended private key
    let xprv = XPrv::derive_from_path(seed, &path).context("Failed to derive key from path")?;

    // Get the raw private key bytes (32 bytes)
    let private_key_bytes = xprv.to_bytes();

    Ok(hex::encode(private_key_bytes))
}

/// Derive a forwarding address, optionally binding it to a post-dispatch hook and metadata.
///
/// Algorithm from celestia-app/x/forwarding/types/address.go:
/// 1. callDigest = sha256(destDomain_32bytes || destRecipient || tokenID [|| hookID || metadata])
/// 2. salt = sha256(FORWARD_VERSION || callDigest)
/// 3. address = address.Module("forwarding", salt)[:20]
/// 4. Encode as bech32 with "celestia" prefix
///
/// Where address.Module(name, key) is:
///   th = sha256(typ)
///   sha256(th || name || 0x00 || key)
///
/// x/forwarding commits the hook and metadata to the address, so an address can only be
/// forwarded with exactly the pair it was derived with; a mismatch is rejected on chain with
/// ErrAddressMismatch. `custom_hook_id` of `None`, empty, or the zero address all mean
/// "mailbox default hook", matching the chain's normalisation, and with no metadata either the
/// address commits to nothing. `custom_hook_metadata` is hex (0x prefix optional), committed as
/// decoded bytes so equivalent encodings agree.
pub fn derive_forwarding_address(
    dest_domain: u32,
    dest_recipient: &str,
    token_id: &str,
    custom_hook_id: Option<&str>,
    custom_hook_metadata: Option<&str>,
) -> Result<String> {
    // Parse dest_recipient as hex (with or without 0x prefix)
    let recipient_hex = dest_recipient.trim_start_matches("0x");
    let recipient_bytes =
        hex::decode(recipient_hex).context("Failed to decode dest_recipient as hex")?;

    if recipient_bytes.len() != 32 {
        anyhow::bail!(
            "dest_recipient must be exactly 32 bytes, got {}",
            recipient_bytes.len()
        );
    }

    // Parse token_id as hex (with or without 0x prefix)
    let token_id_hex = token_id.trim_start_matches("0x");
    let token_id_bytes = hex::decode(token_id_hex).context("Failed to decode token_id as hex")?;

    // Empty or all-zero means the mailbox default hook.
    let hook_bytes = match custom_hook_id {
        Some(hook) if !hook.trim_start_matches("0x").is_empty() => {
            let hook_hex = hook.trim_start_matches("0x");
            let bytes = hex::decode(hook_hex).context("Failed to decode custom_hook_id as hex")?;
            if bytes.len() != 32 {
                anyhow::bail!(
                    "custom_hook_id must be exactly 32 bytes, got {}",
                    bytes.len()
                );
            }
            if bytes.iter().all(|b| *b == 0) {
                None
            } else {
                Some(bytes)
            }
        }
        _ => None,
    };

    // Committed alongside the hook, as decoded bytes.
    let metadata_bytes = match custom_hook_metadata {
        Some(meta) if !meta.trim_start_matches("0x").is_empty() => {
            let meta_hex = meta.trim_start_matches("0x");
            Some(hex::decode(meta_hex).context("Failed to decode custom_hook_metadata as hex")?)
        }
        _ => None,
    };

    // The hook keeps its fixed width (zeroes when absent) so a metadata-only binding cannot
    // collide with a hook-bearing one.
    let bound = hook_bytes.is_some() || metadata_bytes.is_some();

    // Step 1: Encode dest_domain as 32-byte big-endian (right-aligned at offset 28)
    let mut domain_bytes = [0u8; 32];
    domain_bytes[28..32].copy_from_slice(&dest_domain.to_be_bytes());

    // Step 2: callDigest = sha256(destDomain || destRecipient || tokenID [|| hookID || metadata])
    let mut hasher = Sha256::new();
    hasher.update(domain_bytes);
    hasher.update(&recipient_bytes);
    hasher.update(&token_id_bytes);
    if bound {
        hasher.update(hook_bytes.as_deref().unwrap_or(&[0u8; 32]));
        hasher.update(metadata_bytes.as_deref().unwrap_or_default());
    }
    let call_digest = hasher.finalize();

    // Step 3: salt = sha256(FORWARD_VERSION || callDigest). The bound preimage is longer than
    // the unbound one, so the two cannot collide.
    const FORWARD_VERSION: u8 = 1;
    let mut hasher = Sha256::new();
    hasher.update([FORWARD_VERSION]);
    hasher.update(call_digest);
    let salt = hasher.finalize();

    // Step 4: address = address.Module("forwarding", salt)
    // address.Module(name, key) computes:
    //   th = sha256("module")
    //   sha256(th || name || 0x00 || key)

    // Compute th = sha256("module")
    let mut hasher = Sha256::new();
    hasher.update(b"module");
    let th = hasher.finalize();

    // Compute final address = sha256(th || "forwarding" || 0x00 || salt)[:20]
    let mut hasher = Sha256::new();
    hasher.update(th);
    hasher.update(b"forwarding");
    hasher.update([0x00]);
    hasher.update(salt);
    let addr_hash = hasher.finalize();
    let addr_bytes = &addr_hash[..20];

    // Encode as bech32
    let hrp = Hrp::parse("celestia").expect("valid hrp");
    let address =
        bech32::encode::<Bech32>(hrp, addr_bytes).context("Failed to encode address as bech32")?;

    Ok(address)
}

#[cfg(test)]
mod hook_allowlist_tests {
    use super::is_hook_allowed;

    #[test]
    fn default_hook_is_allowed() {
        assert!(is_hook_allowed(None));
        assert!(is_hook_allowed(Some("")));
        assert!(is_hook_allowed(Some(
            "0x0000000000000000000000000000000000000000000000000000000000000000"
        )));
    }

    #[test]
    fn canonical_igp_is_allowed() {
        assert!(is_hook_allowed(Some(
            "0x726f757465725f706f73745f6469737061746368000000040000000000000001"
        )));
        assert!(is_hook_allowed(Some(
            "726F757465725F706F73745F6469737061746368000000040000000000000001"
        )));
    }

    #[test]
    fn attacker_igps_are_rejected() {
        assert!(!is_hook_allowed(Some(
            "0x726f757465725f706f73745f6469737061746368000000040000000000000007"
        )));
        assert!(!is_hook_allowed(Some(
            "0x726f757465725f706f73745f6469737061746368000000040000000000000005"
        )));
        assert!(!is_hook_allowed(Some("0xdeadbeef")));
    }
}

#[cfg(test)]
mod token_allowlist_tests {
    use super::is_token_allowed;

    #[test]
    fn canonical_tia_token_is_allowed() {
        assert!(is_token_allowed(
            "0x726f757465725f61707000000000000000000000000000010000000000000009"
        ));
        assert!(is_token_allowed(
            "726F757465725F61707000000000000000000000000000010000000000000009"
        ));
    }

    #[test]
    fn other_tokens_are_rejected() {
        // third-party TIA token on the canonical mailbox
        assert!(!is_token_allowed(
            "0x726f757465725f61707000000000000000000000000000010000000000000008"
        ));
        // malformed / non-existent ids seen in the DB
        assert!(!is_token_allowed("0x"));
        assert!(!is_token_allowed(""));
        assert!(!is_token_allowed(
            "0x726f757465725f6170700000000000000000000000000000000000000000000009"
        ));
    }
}
