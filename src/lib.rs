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

/// Canonical TIA collateral warp token on Celestia mainnet (on the canonical mailbox).
pub const MAINNET_TIA_TOKEN_ID: &str =
    "0x726f757465725f61707000000000000000000000000000010000000000000009";

/// Canonical IGP on Celestia mainnet (the canonical mailbox's default hook).
pub const MAINNET_CANONICAL_IGP_ID: &str =
    "0x726f757465725f706f73745f6469737061746368000000040000000000000001";

/// Per-network allowlists, shared by the backend and the relayer.
///
/// The relayer (signer) pays whatever IGP fee a forward is quoted. That fee is set by the
/// post-dispatch hook the address is bound to, and by the token's own mailbox hooks and router
/// gas. Hooks, IGPs, mailboxes and warp tokens are all permissionless to create, so accepting
/// an arbitrary `custom_hook_id` or `token_id` lets anyone set the price the relayer pays and
/// drain it. Only trusted, canonical IDs for the network may be configured here.
///
/// Defaults are the Celestia mainnet values; other networks (e.g. Mocha) must set both.
#[derive(clap::Args, Debug, Clone)]
pub struct AllowlistConfig {
    /// Comma-separated warp token IDs that may be forwarded (32-byte hex). At least one is
    /// required. Defaults to the mainnet canonical TIA token.
    #[arg(
        long,
        env = "ALLOWED_TOKEN_IDS",
        value_delimiter = ',',
        default_value = MAINNET_TIA_TOKEN_ID
    )]
    pub allowed_token_ids: Vec<String>,

    /// Comma-separated post-dispatch hook IDs a request may bind as `custom_hook_id`
    /// (32-byte hex). An unset or zero hook (the mailbox default) is always allowed. Defaults
    /// to the mainnet canonical IGP.
    #[arg(
        long,
        env = "ALLOWED_HOOK_IDS",
        value_delimiter = ',',
        default_value = MAINNET_CANONICAL_IGP_ID
    )]
    pub allowed_hook_ids: Vec<String>,
}

/// Validated, normalized allowlists (lowercase 64-char hex, no `0x`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowlist {
    token_ids: Vec<String>,
    hook_ids: Vec<String>,
}

/// Normalize a 32-byte hex ID to lowercase hex without `0x`, or `None` if it is not one.
fn normalize_id(id: &str) -> Option<String> {
    let id = id.trim();
    let id = id
        .strip_prefix("0x")
        .or_else(|| id.strip_prefix("0X"))
        .unwrap_or(id)
        .to_ascii_lowercase();
    (id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

fn parse_id_list(kind: &str, ids: &[String]) -> Result<Vec<String>> {
    ids.iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .map(|id| {
            normalize_id(id)
                .ok_or_else(|| anyhow::anyhow!("invalid {kind} {id:?}: expected 32-byte hex"))
        })
        .collect()
}

impl Allowlist {
    /// Build from raw ID lists. Empty entries are ignored; any malformed entry is an error,
    /// and at least one token ID is required.
    pub fn new(token_ids: &[String], hook_ids: &[String]) -> Result<Self> {
        let token_ids = parse_id_list("token id", token_ids)?;
        if token_ids.is_empty() {
            anyhow::bail!("ALLOWED_TOKEN_IDS must contain at least one token id");
        }
        let hook_ids = parse_id_list("hook id", hook_ids)?;
        Ok(Self {
            token_ids,
            hook_ids,
        })
    }

    pub fn from_config(config: &AllowlistConfig) -> Result<Self> {
        Self::new(&config.allowed_token_ids, &config.allowed_hook_ids)
    }

    /// The Celestia mainnet allowlist (the defaults).
    pub fn mainnet() -> Self {
        Self::new(
            &[MAINNET_TIA_TOKEN_ID.to_string()],
            &[MAINNET_CANONICAL_IGP_ID.to_string()],
        )
        .expect("mainnet allowlist constants are valid")
    }

    /// Log the effective allowlists at startup.
    pub fn log_effective(&self) {
        tracing::info!("Allowed token ids: {}", self.token_ids.join(", "));
        if self.hook_ids.is_empty() {
            tracing::info!("Allowed custom hook ids: none (mailbox default hook only)");
        } else {
            tracing::info!("Allowed custom hook ids: {}", self.hook_ids.join(", "));
        }
    }

    pub fn token_ids(&self) -> &[String] {
        &self.token_ids
    }

    pub fn hook_ids(&self) -> &[String] {
        &self.hook_ids
    }

    /// Returns true if forwarding `token_id` is permitted.
    pub fn is_token_allowed(&self, token_id: &str) -> bool {
        normalize_id(token_id).is_some_and(|id| self.token_ids.contains(&id))
    }

    /// Returns true if forwarding through `hook_id` is permitted. Unset, empty and the zero
    /// address all select the mailbox default hook and are always allowed.
    pub fn is_hook_allowed(&self, hook_id: Option<&str>) -> bool {
        let Some(hook) = hook_id.map(str::trim).filter(|h| !h.is_empty()) else {
            return true;
        };
        let bare = hook
            .strip_prefix("0x")
            .or_else(|| hook.strip_prefix("0X"))
            .unwrap_or(hook);
        if bare.chars().all(|c| c == '0') {
            return true;
        }
        normalize_id(hook).is_some_and(|id| self.hook_ids.contains(&id))
    }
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
mod allowlist_tests {
    use super::{Allowlist, Cli, Command, MAINNET_CANONICAL_IGP_ID, MAINNET_TIA_TOKEN_ID};
    use clap::Parser;

    const MOCHA_TIA_TOKEN_ID: &str =
        "0x726f757465725f61707000000000000000000000000000010000000000000000";
    const MOCHA_CANONICAL_IGP_ID: &str =
        "0x726f757465725f706f73745f6469737061746368000000040000000000000002";

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn default_hook_is_allowed() {
        let a = Allowlist::mainnet();
        assert!(a.is_hook_allowed(None));
        assert!(a.is_hook_allowed(Some("")));
        assert!(a.is_hook_allowed(Some(
            "0x0000000000000000000000000000000000000000000000000000000000000000"
        )));
    }

    #[test]
    fn mainnet_canonical_igp_is_allowed() {
        let a = Allowlist::mainnet();
        assert!(a.is_hook_allowed(Some(MAINNET_CANONICAL_IGP_ID)));
        assert!(a.is_hook_allowed(Some(
            "726F757465725F706F73745F6469737061746368000000040000000000000001"
        )));
    }

    #[test]
    fn attacker_igps_are_rejected() {
        let a = Allowlist::mainnet();
        assert!(!a.is_hook_allowed(Some(
            "0x726f757465725f706f73745f6469737061746368000000040000000000000007"
        )));
        assert!(!a.is_hook_allowed(Some(
            "0x726f757465725f706f73745f6469737061746368000000040000000000000005"
        )));
        assert!(!a.is_hook_allowed(Some("0xdeadbeef")));
    }

    #[test]
    fn mainnet_canonical_tia_token_is_allowed() {
        let a = Allowlist::mainnet();
        assert!(a.is_token_allowed(MAINNET_TIA_TOKEN_ID));
        assert!(
            a.is_token_allowed("726F757465725F61707000000000000000000000000000010000000000000009")
        );
    }

    #[test]
    fn other_tokens_are_rejected() {
        let a = Allowlist::mainnet();
        // third-party TIA token on the canonical mailbox
        assert!(!a.is_token_allowed(
            "0x726f757465725f61707000000000000000000000000000010000000000000008"
        ));
        // the Mocha token is not valid on mainnet
        assert!(!a.is_token_allowed(MOCHA_TIA_TOKEN_ID));
        // malformed / non-existent ids seen in the DB
        assert!(!a.is_token_allowed("0x"));
        assert!(!a.is_token_allowed(""));
        assert!(!a.is_token_allowed(
            "0x726f757465725f6170700000000000000000000000000000000000000000000009"
        ));
    }

    #[test]
    fn mocha_allowlist() {
        let a = Allowlist::new(&s(&[MOCHA_TIA_TOKEN_ID]), &s(&[MOCHA_CANONICAL_IGP_ID])).unwrap();
        assert!(a.is_token_allowed(MOCHA_TIA_TOKEN_ID));
        assert!(!a.is_token_allowed(MAINNET_TIA_TOKEN_ID));
        assert!(a.is_hook_allowed(Some(MOCHA_CANONICAL_IGP_ID)));
        assert!(!a.is_hook_allowed(Some(MAINNET_CANONICAL_IGP_ID)));
        assert!(a.is_hook_allowed(None));
    }

    #[test]
    fn multiple_entries_and_whitespace() {
        let a = Allowlist::new(
            &s(&[
                MAINNET_TIA_TOKEN_ID,
                " 0X726F757465725F61707000000000000000000000000000010000000000000008 ",
                "",
            ]),
            &s(&[]),
        )
        .unwrap();
        assert_eq!(a.token_ids().len(), 2);
        assert!(a.is_token_allowed(
            "0x726f757465725f61707000000000000000000000000000010000000000000008"
        ));
        // no hooks configured: only the mailbox default
        assert!(a.is_hook_allowed(None));
        assert!(!a.is_hook_allowed(Some(MAINNET_CANONICAL_IGP_ID)));
    }

    #[test]
    fn invalid_config_is_rejected() {
        assert!(Allowlist::new(&s(&[]), &s(&[])).is_err());
        assert!(Allowlist::new(&s(&["", " "]), &s(&[])).is_err());
        assert!(Allowlist::new(&s(&["0x1234"]), &s(&[])).is_err());
        assert!(Allowlist::new(&s(&[MAINNET_TIA_TOKEN_ID]), &s(&["not-hex"])).is_err());
        let not_hex = format!("0x{}", "g".repeat(64));
        assert!(Allowlist::new(&s(&[&not_hex]), &s(&[])).is_err());
    }

    #[test]
    fn cli_defaults_are_mainnet() {
        let cli = Cli::parse_from(["forwarding-relayer", "backend", "--db-path", "x.db"]);
        let Command::Backend(cfg) = cli.command else {
            panic!("expected backend")
        };
        assert_eq!(
            Allowlist::from_config(&cfg.allowlist).unwrap(),
            Allowlist::mainnet()
        );
    }

    #[test]
    fn cli_flags_override_defaults() {
        let cli = Cli::parse_from([
            "forwarding-relayer",
            "backend",
            "--db-path",
            "x.db",
            "--allowed-token-ids",
            &format!("{MOCHA_TIA_TOKEN_ID},{MAINNET_TIA_TOKEN_ID}"),
            "--allowed-hook-ids",
            MOCHA_CANONICAL_IGP_ID,
        ]);
        let Command::Backend(cfg) = cli.command else {
            panic!("expected backend")
        };
        let a = Allowlist::from_config(&cfg.allowlist).unwrap();
        assert_eq!(a.token_ids().len(), 2);
        assert!(a.is_token_allowed(MOCHA_TIA_TOKEN_ID));
        assert!(a.is_hook_allowed(Some(MOCHA_CANONICAL_IGP_ID)));
        assert!(!a.is_hook_allowed(Some(MAINNET_CANONICAL_IGP_ID)));
    }
}
