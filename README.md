# Forwarding Relayer

Cross-chain token forwarding from Celestia to an EVM chain via Hyperlane.

When tokens (utia) are sent to a forwarding address on Celestia, the relayer detects the deposit and submits a `MsgForward` transaction. The Celestia forwarding module locks the tokens and dispatches a Hyperlane message. The Hyperlane relayer relays it to the destination EVM chain, where wrapped tokens (wTIA) are minted.

## Architecture

```
 Celestia (69420)                              Anvil EVM (1234)
┌─────────────────────────┐                   ┌─────────────────────┐
│                         │                   │                     │
│  Forwarding Address     │                   │  wTIA (HypSynthetic)│
│         │               │                   │         ▲           │
│    1. deposit utia      │                   │         │           │
│         │               │                   │    4. mint wTIA     │
│         ▼               │   3. Hyperlane    │         │           │
│  Forwarding Module ─────┼──── message ─────►│  Hyperlane Mailbox  │
│  (collateral + mailbox) │  (Hyperlane relay)│                     │
│         ▲               │                   └─────────────────────┘
│         │               │
│    2. MsgForward        │
│    (forwarding relayer) │
└─────────────────────────┘
```

## Guides

- **[Running the E2E Test](docs/running-e2e-tests.md)**: Start all services, forward tokens, and verify the result in one command
- **[Deploying a New Warp Route](docs/deploying-new-warp-route.md)**: Deploy Hyperlane contracts and set up a new token bridge between Celestia and an EVM chain
- **[Forwarding Tokens for Existing Warp Routes](docs/forwarding-existing-warp-routes.md)**: Use the relayer to bridge tokens through an already-deployed warp route
- **[Forwarding Backend API](docs/backend-api.md)**: HTTP reference for deriving forwarding addresses, managing pending requests, and scraping backend metrics
- **[Running Under systemd](docs/running-under-systemd.md)**: Install and manage the backend and relayer as separate host services

## Quick Start

```bash
# Run the E2E test (starts containers, deploys contracts, forwards tokens, verifies)
make e2e
```

This will:
1. Start Celestia, Anvil, and Hyperlane containers
2. Wait for Hyperlane contract deployment
3. Start the backend and forwarding relayer in-process
4. Derive a forwarding address, create a forwarding request
5. Fund the forwarding address with 1,000,000 utia
6. Wait for the relayer to detect the deposit and submit `MsgForward`
7. Wait for the Hyperlane relayer to relay the message to Anvil
8. Verify the wTIA balance increased on Anvil

Expected output:
```
SUCCESS! 1000000 utia forwarded from Celestia to Anvil as wTIA
```

## Prerequisites

- [Docker](https://docs.docker.com/get-docker/) and Docker Compose
- [Rust](https://rustup.rs/) toolchain

## Manual Step-by-Step

### 1. Start the environment

```bash
make start
```

Use `make docker-build-hyperlane` only if you want to override the published `hyperlane-init` image locally while keeping the same Compose tag.

Wait for `hyperlane-init` to exit with code 0 (`docker ps` to check).

To also start Prometheus and Grafana for local metrics testing, enable the optional `monitoring`
profile:

```bash
docker compose --profile monitoring up --detach
```

Prometheus will be available at `http://localhost:9095` and Grafana at `http://localhost:3000`
with `admin` / `admin`.

### 2. Fund the relayer account

The relayer needs gas for `MsgForward` transactions:

```bash
docker exec celestia-validator celestia-appd tx bank send \
  default celestia1y3kf30y9zprqzr2g2gjjkw3wls0a35pfs3a58q 10000000utia \
  --fees 800utia --yes --chain-id celestiadev --node http://localhost:26657
```

### 3. Start the backend

```bash
ALLOWED_TOKEN_IDS=<TOKEN_ID> ./target/release/forwarding-relayer backend --port 8080
```

The default allowlists are the mainnet IDs; see [Network Allowlists](#network-allowlists).

### 4. Register a forwarding request

```bash
# Derive the forwarding address (TOKEN_ID from Hyperlane deployment)
make derive-address TOKEN_ID=0x...

# Create the request
curl -X POST http://localhost:8080/forwarding-requests \
  -H "Content-Type: application/json" \
  -d '{
    "forward_addr": "<address from derive-address>",
    "dest_domain": 1234,
    "dest_recipient": "0x000000000000000000000000f39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
    "token_id": "0x..."
  }'
```

### 5. Start the forwarding relayer

```bash
RUST_LOG=info ALLOWED_TOKEN_IDS=<TOKEN_ID> ./target/release/forwarding-relayer relayer \
  --celestia-grpc http://localhost:9090 \
  --backend-url http://localhost:8080 \
  --private-key-hex "6e30efb1d3ebd30d1ba08c8d5fc9b190e08394009dc1dd787a69e60c33288a8c"
```

### 6. Send tokens and verify

```bash
# Fund the forwarding address
make send-to-address ADDR=<forwarding address> AMOUNT=1000000

# After ~30s, check wTIA balance on Anvil
WARP_TOKEN=$(awk '/addressOrDenom:/ {addr=$2} /chainName: rethlocal/ {print addr}' ./testnet/hyperlane/registry/deployments/warp_routes/TIA/celestiadev-rethlocal-config.yaml | tr -d '"')
cast call $WARP_TOKEN "balanceOf(address)(uint256)" 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 --rpc-url http://localhost:8545
```

## Services

| Service | Port | Description |
|---------|------|-------------|
| celestia-validator | 26657 (RPC), 9090 (gRPC) | Celestia node with Hyperlane + forwarding modules |
| anvil | 8545 | Standalone EVM chain (chain-id 1234) |
| relayer | - | Hyperlane relayer (v1.7.0) |
| celestia-bridge | 26658, 2121 | Celestia bridge node |
| hyperlane-init | - | Deploys Hyperlane contracts on both chains (runs once) |

## Configuration

| Parameter | Value |
|-----------|-------|
| Celestia domain | 69420 |
| Anvil domain | 1234 |
| Anvil test account | `0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266` |
| Relayer address | `celestia1y3kf30y9zprqzr2g2gjjkw3wls0a35pfs3a58q` |
| ISM | TestISM (testing only) |

## Network Allowlists

The relayer key pays every forward's IGP fee. That fee is set by the bound post-dispatch hook and
by the token's mailbox hooks and router gas, and hooks, IGPs, mailboxes and warp tokens are all
permissionless to create. So both `backend` and `relayer` accept only an explicit per-network
allowlist (comma-separated 32-byte hex, case-insensitive):

| Env var / flag | Purpose | Default |
|----------------|---------|---------|
| `ALLOWED_TOKEN_IDS` / `--allowed-token-ids` | Warp tokens that may be forwarded (at least one) | mainnet canonical TIA |
| `ALLOWED_HOOK_IDS` / `--allowed-hook-ids` | Hooks a request (or `CUSTOM_IGP_HOOK`) may bind as `custom_hook_id`. Unset or zero (the mailbox default hook) is always allowed. | mainnet canonical IGP |

Set the same values on the backend and the relayer. Both validate at startup and log the effective
lists. The relayer refuses to start if `CUSTOM_IGP_HOOK` is not allowed.

| Network | `ALLOWED_TOKEN_IDS` | `ALLOWED_HOOK_IDS` |
|---------|---------------------|--------------------|
| Mainnet (`celestia`) | `0x726f757465725f61707000000000000000000000000000010000000000000009` (default) | `0x726f757465725f706f73745f6469737061746368000000040000000000000001` (default) |
| Mocha (`mocha-4`) | `0x726f757465725f61707000000000000000000000000000010000000000000000` | `0x726f757465725f706f73745f6469737061746368000000040000000000000002` |

Only add IDs whose owner you trust: the owner of an allowed token, its mailbox, or an allowed IGP
controls the fee the relayer pays. For the local devnet, set both to the IDs from your Hyperlane
deployment.

## Makefile Targets

```
make start              Start all Docker containers
make stop               Stop containers and remove volumes
make e2e                Full E2E test (start, deploy, forward, verify)
make docker-build-hyperlane  Optional local override for the hyperlane-init image
make derive-address     Derive forwarding address for Anvil
make transfer           Direct Hyperlane warp transfer (no forwarding)
make send-to-address    Send utia to a Celestia address
make query-balance      Query wTIA balance on Anvil
```

To include Prometheus and Grafana when starting the stack manually, use:

```bash
docker compose --profile monitoring up --detach
```
