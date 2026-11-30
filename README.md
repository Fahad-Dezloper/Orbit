# Orbit

**An open-source market-depth protocol for real-world assets on Stellar.**

A price feed tells a lender what one token is worth. Orbit tells it **how many dollars of that
token could actually be sold on Stellar right now**, before the price collapses, and turns that
into a collateral limit a lending protocol can enforce on-chain.

Orbit is a public good: the code is Apache-2.0, the data is free to read, and anyone can run
their own instance and oracle. No account, key or permission is needed to use it.

**Live:** [docs](https://fahad-dezloper.github.io/Orbit/) ·
[dashboard](https://fahad-dezloper.github.io/Orbit/dashboard/) ·
[JSON API](https://fahad-dezloper.github.io/Orbit/v1/latest.json) ·
[on-chain oracle (testnet)](https://stellar.expert/explorer/testnet/contract/CCOI2QVXHQIX7ZADUT5LSJPDAQSKPEINUK6HCMCSCZTWLB5BK7W4CBUQ) ·
[release notes](CHANGELOG.md)

## Why it exists

On 22 February 2026 the YieldBlox pool on Blend lost about $10.97M. One order on a market that
traded under $1 an hour moved USTRY from $1.05 to $106.7, and the pool lent against that price.
The contracts had no bug. The missing input was **depth**: nobody measured whether the
collateral could actually be sold.

Auditors prescribed market-depth validation afterwards. On Stellar that is hard to do by hand:
much of the RWA market sits in AMM pools that order-book tools never see (for USDY, 99% of the
sellable depth is in Sushi and Aquarius pools), and RWA tokens often trade on no exchange, so there
is no outside price to check against. Orbit measures order books and AMM pools together,
continuously, and publishes the result where contracts can read it.

## What it measures

For every token, at 2%, 10% and 25% price drops, plus a 12-point curve from 0.5% to 50%: the US
dollars a seller could raise across **every venue Orbit reads** (SDEX, Aquarius, Soroswap and
Sushi) before the **average** sale price falls that far below one fair reference price.

Live reading, 30 Nov 2026, 10% drop:

| Token | Sellable on Stellar | Where |
| --- | ---: | --- |
| PYUSD | $3.30M | Aquarius $2.98M, Sushi $249K, SDEX $77K |
| deJAAA (Centrifuge) | $1.61M | Sushi v3 |
| deJTRSY (Centrifuge) | $1.50M | Sushi v3 |
| CETES (Etherfuse) | $402K | SDEX $274K, Aquarius $128K |
| USTRY (Etherfuse) | $382K | SDEX $265K, Aquarius $112K, Soroswap $4K |
| USDY (Ondo) | $333K | Sushi $223K, Aquarius $108K, SDEX $2K |
| EURC | $265K | SDEX $217K, Soroswap $43K, Aquarius $5K |
| AQUA | $211K | SDEX $134K, Aquarius $77K |
| USDGLO | $160K | Aquarius |
| SolvBTC | $155K | Aquarius (paid in XLM, counted after converting it to USDC) |
| TESOURO (Etherfuse) | $64K | SDEX $53K, Aquarius $11K |
| 34 more tokens | about $0 | BENJI, WisdomTree funds and others: no buyers on Stellar |

Aquarius includes pools paired against sUSD, priced from sUSD's own USDC market. The figures
are cross-checked against live Stellar Broker and Horizon quotes in
[`docs/measurements/2026-11-30-validation.md`](docs/measurements/2026-11-30-validation.md).

46 tokens in all: Etherfuse bonds, Ondo USDY, Franklin Templeton (BENJI), WisdomTree funds,
Centrifuge, and every other token a Stellar lender accepts as collateral.

**What lenders hold against it.** Orbit also reads lenders' positions. Templar's two deJAAA
markets held about **$4.2M of deJAAA** as collateral, more than everything on Stellar could
absorb (about $1.6M at a 10% drop). That is the exact situation Orbit exists to flag.

## How it works

1. **Read every market.** SDEX order books (USDC and XLM), Aquarius pools (constant-product,
   concentrated and stable, against USDC, XLM and sUSD), Soroswap pairs and Sushi v3 pools.
   `orbit pools` scans every venue for pools not read yet.
2. **Trust nothing it can't check.** A token counts only if its issuer's own `stellar.toml`
   (SEP-1) lists it, which keeps out impostor tokens with the same code. A pool counts only if
   its tokens match addresses Orbit derives itself and its reserves match what the token
   contracts say it holds.
3. **One fair price.** The reference is the upper median of venues with real depth, so a thin
   market cannot set it. A token with a single deep market has no second opinion, so there that
   market sets its own reference (deJAAA, deJTRSY, USDGLO and SolvBTC today); see
   [known limits](https://fahad-dezloper.github.io/Orbit/security/limits/).
4. **Measure the exit.** Walk each order book and pool from that price, at every band, in
   fixed-point maths that always rounds towards less depth. Proceeds paid in XLM count only at
   the USDC they fetch, with the band applied to both sales together.
5. **Keep the worst of the week.** The published figure is the lowest reading of the last 7
   days, with at least 12 readings and no gap over 2 hours in the last 24. One low reading
   lowers it at once; a rise counts only after a week. Reading times are randomized.
6. **Turn it into a limit.** At a lender's liquidation bonus: how much collateral could be
   cleared, halved as a safety margin. That is the recommended cap.
7. **Publish it on-chain.** The figures go to a Soroban contract any lending contract can read
   in the same transaction as a borrow.

Every rule, step by step: [`docs/METHODOLOGY.md`](docs/METHODOLOGY.md). Where it stops
protecting you: [`docs/THREATS.md`](docs/THREATS.md).

## Use it

**JSON (no key, CORS open):**

```bash
curl -s https://fahad-dezloper.github.io/Orbit/v1/latest.json            # every token and venue
curl -s https://fahad-dezloper.github.io/Orbit/v1/assets/USTRY.json      # windowed figure per band
curl -s https://fahad-dezloper.github.io/Orbit/v1/assets/USTRY/cap.json  # recommended collateral cap
curl -s https://fahad-dezloper.github.io/Orbit/v1/lenders.json           # what lenders hold vs exit
```

**From a Soroban contract** (testnet oracle, live mainnet figures):

```rust
let rec = OrbitClient::new(&env, &oracle)
    .fresh_depth(&Asset::Stellar(token), &1000, &3600)   // 10% band, at most 1 hour old
    .expect("no fresh depth: accept no new exposure");
if new_total_usd > rec.exit_usd / 2 { panic!("collateral above what the market can absorb"); }
```

Full guide: [reading the oracle](https://fahad-dezloper.github.io/Orbit/contract/reading/).
A lending contract that enforces this end to end is in `contracts/demo-lender`, and
`contracts/depth-guard` wraps any SEP-40 price oracle so a Blend pool can use depth without
code changes.

## Run your own

```bash
git clone https://github.com/Fahad-Dezloper/Orbit.git && cd Orbit
cp .env.example .env
docker compose up -d        # API on 127.0.0.1:8080, dashboard on 127.0.0.1:3100
```

Your own on-chain oracle:

```bash
scripts/deploy-oracle.sh --network testnet          # deploys and prints the .env lines
mkdir -p secrets && stellar keys show orbit-publisher > secrets/publisher.key && chmod 600 secrets/publisher.key
docker compose --profile publisher up -d            # publishes your figures to it
```

Full guide: [self-hosting](https://fahad-dezloper.github.io/Orbit/guides/self-hosting/). The
public instance itself runs with no server, from a GitHub Actions workflow that measures about
every 30 minutes and deploys the docs, dashboard and API to GitHub Pages; fork it to run yours.

## Command line

```bash
cargo run --release -p orbit-cli -- measure                 # every token, as a table
cargo run --release -p orbit-cli -- measure --asset USTRY   # one token, every venue
cargo run --release -p orbit-cli -- measure --json          # machine-readable
cargo run --release -p orbit-cli -- pools                   # pools holding these tokens that are not pinned yet
python3 scripts/validate-depth.py                           # cross-check against live router quotes
```

Read-only: Horizon GETs and Soroban simulations. Nothing is signed.

## Repository

| Path | What |
| --- | --- |
| `crates/orbit-core` | Depth maths: fixed point, order-book and AMM exits, reference price, windowed minimum, offer filters. No I/O |
| `crates/orbit-ingest` | Horizon, Soroban RPC, SEP-1 and lender readers; pool verification |
| `crates/orbit-cli` | `orbit measure`, `orbit pools` |
| `crates/orbit-api` | Scheduled measurement, append-only history, HTTP API, static export |
| `crates/orbit-publisher` | Publishes complete windows to the oracle; never replays; refuses mainnet without a flag |
| `contracts/depth-oracle` | The on-chain depth oracle (Soroban) |
| `contracts/depth-guard` | Depth-aware SEP-40 price-oracle wrapper for lenders |
| `contracts/demo-lender` | A lending pool that caps collateral by depth (local demo) |
| `web/` | Dashboard (Next.js) |
| `docs-site/` | Documentation (Mintlify), served at the link above |
| `docs/` | Design notes: idea, architecture, methodology, threats, security, plan |
| `scripts/` | Oracle deployment, local end-to-end demos, depth validation |

## Build and test

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd contracts/depth-oracle && cargo test)       # each contract is its own workspace
(cd web && npm ci && npx tsc --noEmit)
```

Local end-to-end demos (Docker quickstart network, nothing public):

```bash
stellar container start local
./scripts/local-publish-demo.sh      # live mainnet figures -> local oracle -> read back
./scripts/blocked-borrow-demo.sh     # a lender refuses collateral the market cannot absorb
```

## Status

| Piece | State |
| --- | --- |
| Measurement, history, API, dashboard, docs | Live, every ~30 minutes |
| On-chain depth oracle | Live on **testnet** with mainnet figures |
| Self-hosting (Docker) | Ready, tested end to end on a local network |
| Depth guard (SEP-40 wrapper for Blend) | Built and tested on a local network; not deployed |
| Mainnet oracle | After an external audit |
| Not yet measured | Curve, Comet and Stellar Broker have no pools for these tokens today; classic Stellar AMM pools (about $18K for these tokens), three-token and Curve pools; XLM and USDC themselves |

Everything planned and done: [`docs/PLAN.md`](docs/PLAN.md).

## Principles

- **Read-only.** Measuring never signs anything. Only the publisher signs, and only to its own
  oracle.
- **Fail closed.** Missing, stale or inconsistent data publishes nothing, never an old number.
- **Conservative.** Every rounding understates depth.
- **Reproducible.** Every figure can be recomputed from the stored readings behind it.

## Contributing

Orbit is built for the Stellar ecosystem and gets better with more eyes: new tokens, new pools,
wrong-figure reports and integrations are all welcome. Start with
[CONTRIBUTING.md](CONTRIBUTING.md). Report security issues privately as described in
[SECURITY.md](SECURITY.md).

## License

Apache-2.0. See [LICENSE](LICENSE).
