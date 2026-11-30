# Orbit: the idea

> Read this first if you are new to the project (human or agent). It explains what Orbit is,
> why it exists, and what has been proved so far.

## One sentence

Orbit publishes, for every real-world-asset (RWA) token on Stellar, **how much of it can
actually be sold right now**, so lending protocols can cap collateral by what the market can
absorb instead of trusting a price alone.

## The problem

A price feed answers "what is one token worth?". It does not answer "if a lender had to sell
the collateral, could it?". Those are different questions, and on thin markets the gap
between them is where money is lost.

- **22 Feb 2026, YieldBlox pool on Blend V2: $10.97M lost.** The attacker pushed the price
  of USTRY on a near-empty order book, the oracle reported that price accurately, and the
  pool lent against it. Nothing was hacked. Reflector reported what the market showed, and
  Blend's contracts had no bug. The missing input was **depth**.
- After the exploit, auditors prescribed three fixes: minimum liquidity thresholds, circuit
  breakers, and market depth validation. Thresholds exist in-house at some protocols. A
  circuit breaker (Sun Zu Lab's Oracle Shield) uses SDEX depth as one input to a price score;
  Damper (open source, not deployed) measures the cost to clear the SDEX book. Orbit works on
  the third: a sellable-dollar figure across order books **and** AMM pools, and a cap from it.

## What we measured (live, read-only, 30 Nov 2026)

Dollars a seller could raise on the venues Orbit reads before the average price falls 10%.

| Token | Sellable | Note |
| --- | ---: | --- |
| deJAAA (Centrifuge) | $1.61M | One Sushi v3 pool; about $4.2M of it is collateral on Templar |
| USTRY (US Treasuries) | $389K | SDEX and Aquarius |
| CETES (Mexican bills) | $386K | mostly SDEX |
| USDY (Ondo) | $333K | 99% in AMM pools |
| TESOURO (Brazil bonds) | $66K | shallow |
| 6 more Etherfuse bond tokens | about $0 | no price on any venue |

deJAAA is the sharpest case. Templar's markets (contracts on NEAR) hold about $4.2M of it as
collateral, by Templar's own figures, against about $1.6M that could be sold on Stellar at a 10%
drop. A full liquidation would not clear there. (Earlier notes said deJAAA had no Stellar market;
its Sushi pool was not read then.)

## What Orbit is

1. **A measurement engine** (Rust) that reads public Stellar data (Horizon order books,
   Soroban AMM pool reserves) and computes exit liquidity per asset at several slippage
   bands, continuously.
2. **Manipulation resistance**: depth that appears and disappears is discounted. We publish
   the minimum over a time window, never a single snapshot.
3. **An on-chain oracle** (Soroban contract) that publishes the depth figure per asset with a
   SEP-40-style read interface, so any Stellar protocol can read it by config.
4. **A public API and dashboard** with the full history, so risk teams and reviewers can
   audit every number.

## Who uses it

- **Lending protocols** (Blend pool creators, Templar, Oracle Shield operators): cap
  collateral at a fraction of measured depth. Example rule: "accept at most 50% of the
  lowest 7-day exit depth."
- **Circuit breakers** (Oracle Shield): depth is the missing liquidity input their own threat
  model asks for (Tamper.1, "minimum liquidity rules").
- **Issuers** (Etherfuse, Ondo, Centrifuge): proof their token is liquid enough to be
  collateral.
- **Risk teams, auditors and researchers**: the first historical record of Stellar RWA depth.

## The standing constraint

"I don't want to depend on any other service to exist. I want to be the one others integrate
with." Orbit reads only public chain data. If every protocol ignored it, it would still
publish.

## What is explicitly out of scope

- We do not build a lending protocol, a liquidation engine, or a price oracle. Reflector does
  price; we do depth, next to it.
- We never trade, place orders, or touch mainnet funds. Measurement is read-only. Any
  "manipulation" demos run only on a local network.
