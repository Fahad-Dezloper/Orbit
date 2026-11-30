# Demo: exit liquidity for Stellar RWAs

A five-minute walkthrough. Figures are from live, read-only measurements of Stellar mainnet on
30 Nov 2026 unless a date says otherwise.

## 1. The problem

In February 2026 the YieldBlox pool on Blend lost **$10.97M** against a token whose
market price had been pushed by a single order. The oracle reported what the market showed, and
the market was so thin that the collateral could not be sold when it had to be. A price feed says what one token is worth; it does not say
how much of it can be sold.

Auditors prescribed **market-depth validation** afterwards. Order-book checks alone miss much of
the RWA market, which sits in AMM pools.

## 2. What it measures, live

| Asset | Exit @10% | Where it is | Verdict |
| --- | ---: | --- | --- |
| deJAAA | $1,612,242 | Sushi v3 | healthy |
| USTRY | $388,866 | SDEX, Aquarius, Soroswap | healthy |
| CETES | $385,669 | SDEX, Aquarius | healthy |
| USDY | $333,124 | Sushi and Aquarius; SDEX only **$2.3K** | healthy |
| TESOURO | $66,343 | SDEX, Aquarius | shallow |
| MEX, CETESZ, EUROB, GILTS, KTB, MEXe | **$0** | bids only, no price on any venue | dead |

- Measuring the SDEX alone gets USDY wrong by more than **100x**: its market is in AMM pools.
- Templar's markets hold about **$4.2M** of deJAAA as collateral (Templar's own figures), against
  $1.6M that could be sold on Stellar at a 10% drop.

## 3. The number a lender actually needs

A liquidator paid a bonus `b` only acts if it can sell the seized collateral at most `b`
below the price. So **the exit at band `b` is the most collateral that can be liquidated
on-chain at that bonus.** Orbit computes that curve for every asset, from 0.5% to 50%:

- USTRY at a 5% bonus: **$331,346** can be liquidated right now. Above that, a pool is
  holding bad debt it cannot clear.
- `GET /v1/assets/USTRY/cap?bonus_bps=500&safety_bps=5000` turns the windowed minimum of that
  figure into a recommended collateral cap.

## 4. A lender that checks depth, live

`scripts/blocked-borrow-demo.sh` runs the whole chain on a local network: a live mainnet
measurement, published to the depth oracle, read by a small lending pool
(`contracts/demo-lender`) that refuses collateral the market could not absorb. The pool
takes collateral up to the depth within 10%, less a 50% safety margin. Run of 30 Nov 2026:

```
== what the pool sees (cap = depth within 10% x 50%)
  USTRY  cap $194,510
  KTB    cap $0
  deJAAA cap $806,121   (Templar reports about $4.2M of it as collateral)

== deposits
  ACCEPTED  alice: $150,000 of USTRY
  REFUSED   bob:   $100,000 of USTRY (pool would exceed)   DepthCapExceeded: the market cannot absorb it
  ACCEPTED  bob:   $20,000 of USTRY
  REFUSED   alice: $1,000 of KTB (priced, unsellable)      DepthCapExceeded: the market cannot absorb it
  REFUSED   alice: $2,000,000 of deJAAA (over the cap)     DepthCapExceeded: the market cannot absorb it
  REFUSED   alice: $1,000 of USDC (not measured)           NoFreshDepth: no depth data, no collateral

== pool totals
  USTRY collateral $170,000 of cap $194,510
  KTB   collateral $0
```

The check is one cross-contract call (`fresh_depth`) and one comparison; a Blend-style pool
could add it to its supply path.

## 5. How fast and how cheap

| | |
| --- | --- |
| Full scan: 46 tokens, 122 venues | about **27 s** on a GitHub Actions runner (30 Nov 2026) |
| Depth maths for one asset's full 12-band curve | **22 µs** (measured 22 Nov 2026) |
| Measurement cadence / published window | about every 30 min / minimum over 7 days, at least 12 samples in 24h |
| On-chain oracle reads | SEP-40 style: `depth`, `depths`, `fresh_depth`, `last_timestamp` |
| Tests | 166 (124 workspace, 11 oracle contract, 23 depth guard, 8 demo lender) |

The scan is network-bound: the maths is four orders of magnitude faster than the I/O.

## 6. Why it is trustworthy

- **Read-only.** The engine never signs. Pools are read by simulation only.
- **Identity from first principles.** Issuers are checked against their own `stellar.toml`
  (SEP-1); pool tokens must equal Stellar Asset Contract ids derived locally from the
  network id. Impostor tokens with the same code are rejected.
- **One reference price.** Every venue is measured from the upper median of the venues that hold
  real depth; a thin venue cannot move it. A token with one deep market sets its own reference,
  which is stated as a limit (`METHODOLOGY.md` §4).
- **Brief liquidity cannot raise the figure.** Published depth is the 7-day minimum, so liquidity
  parked for one measurement changes nothing.
- **Fails closed.** Stale data, thin windows or an unreadable oracle publish nothing.
- **Every rounding understates depth.** Fixed-point, no floats.

## 7. Next to other tools

| | Price oracles (Reflector, RedStone NAV) | Oracle Shield | Damper | **Orbit** |
| --- | --- | --- | --- | --- |
| Question answered | what is it worth | is this price trustworthy | what does it cost to move the book | **how much can be sold** |
| Depth measured | – | SDEX, as a score input | SDEX, USDC cost to clear | ✓ SDEX + Aquarius + Soroswap + Sushi, 12 bands to 50% |
| Soroban AMMs (incl. concentrated) | – | – | – | ✓ verified against on-chain balances |
| Works with no CEX listing | ✓ | compares with a CEX price | ✓ | ✓ reference from Stellar venues |
| Collateral cap for a liquidation bonus | – | – | – | ✓ |
| On-chain | price | circuit breaker | wrapper, not deployed | ✓ depth oracle (testnet) |
| History of depth | – | – | – | ✓ append-only, since 21 Nov 2026 |

USDY is the test case: about 99% of its exit is in AMM pools, so an SDEX-only view sees very
little of it. Oracle Shield and Damper answer different questions, and either can read Orbit's
AMM-inclusive figure.

Building this in-house means: the order-book unit conventions, constant-product exit maths
against an external reference, pool discovery and on-chain verification, SAC derivation,
reference selection, windowing, history storage, an oracle contract and a publisher, each
tested. The history cannot be rebuilt at all: depth that was not recorded is gone.

## 8. Where it stands

- Live: engine, API, dashboard, liquidation curve and cap, publisher, methodology.
- Proven end to end: a lending pool that refuses collateral the market cannot absorb.
- On-chain: oracle deployed on testnet carrying live mainnet figures
  ([`deployments/testnet.md`](deployments/testnet.md)). Mainnet after an external audit.
- Next: audit of the contract and publisher, then mainnet; order books from a second source.

## Running the demo

```bash
cargo run --release -p orbit-api            # measures every 30 min, serves :8080
cd web && npm run dev                        # dashboard on :3100
curl 'localhost:8080/v1/assets/USTRY/cap?bonus_bps=500'
```
