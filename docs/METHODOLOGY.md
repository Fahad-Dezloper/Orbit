# Methodology

How Orbit turns public Stellar market data into one depth figure per asset, written so a
protocol risk team can check each step. Every rule here is implemented in `orbit-core`
(pure, no I/O) or `orbit-ingest` (reads and verification), and every figure can be
recomputed from a stored snapshot.

## 1. The question

> How many US dollars could be raised selling this asset on Stellar right now, before the
> **average** sale price falls more than a band `s` below the reference price?

The average price is used, not the last fill, because a liquidator's loss is what it receives
on average against what the collateral was valued at. Bands: 2%, 10% and 25% are published;
the liquidation curve samples 12 bands from 0.5% to 50%.

## 2. Assets

An asset is the pair (code, issuer), never the code alone. It is measured only if the
issuer's own `stellar.toml` (SEP-1, at the registered home domain) lists that exact code and
issuer. Horizon's asset list is never used to discover issuers: it contains impostor tokens.

## 3. Venues

| Venue | Read from | Exit computed by |
| --- | --- | --- |
| SDEX order book vs USDC, vs XLM | Horizon `/order_book`, 200 levels, exact `price_r` | walking bids (§5.1) |
| Constant-product pools (Aquarius standard, Soroswap) | Soroban RPC simulation: reserves, fee | closed form (§5.2) |
| Concentrated and stable pools (Aquarius) | Soroban RPC simulation: the pool's own `estimate_swap` | sampled quotes (§5.3) |

Pools are pinned in `assets.toml` and verified on every read: their two tokens must equal the
Stellar Asset Contract ids derived locally as `sha256(network id, asset)`, their reported
type must match how they are pinned, and what they report (reserves, quoted outputs) must not
exceed what the token contracts themselves say the pool holds. A pool that fails verification, or cannot be read, is
left out and noted. Leaving a venue out can only understate depth.

### 3.1 Counter tokens other than USDC and XLM

Some pools pair an asset against a third token, for example Etherfuse bonds against
synt.tech's sUSD. Each such token is declared in a `[[counter]]` table in `assets.toml` with
its code, issuer and home domain, and one pinned pool of it against USDC that prices it.

- **Identity.** The token is used only if its issuer's own `stellar.toml` lists that exact
  code and issuer, the same SEP-1 rule as for measured assets. Pools against it must hold its
  locally derived SAC id, like every other pool.
- **Price.** USD per unit is the pricing pool's own quote for selling one unit of the token
  for USDC (fee included, rounded down). The pricing pool is read and verified like any other
  pool. No price is ever assumed, not even for a token that claims a $1 peg: sUSD is not
  redeemable and in Nov 2026 sold for about $0.990.
- **Minimum depth.** The price is used only if at least $5,000 of USDC can be raised selling
  the token into the pricing pool within 2% of that price. A thinner pool is too cheap to move.
- **Fail closed.** Without a price (pool unreadable, too thin, or the issuer's file does not
  list the token), the token's pools are not counted and a note says why. A failed read also
  marks the report incomplete; a market that is simply too thin does not, because it is a
  fact about the market, not a gap in the data.

Decimals are handled as for assets: a contract-only counter token with more than 7 decimals
is scaled down to 7, rounding down.

As of 30 Nov 2026 sUSD is priced from the Aquarius concentrated sUSD/USDC pool. XLD
(XLM Domains) is confirmed by SEP-1, but its only USDC pool holds about $307, so its pools
(USTRY/XLD on Aquarius and Soroswap) are pinned and verified but not counted.

All reads are simulations or GETs. Nothing is signed.

## 4. The reference price

Each venue reports its own price in USD (book: mid of best bid and best ask; constant-product
pool: `y / x`; quoted pool: average price of a one-unit sale). A venue may help set the
reference only if it holds at least $100 **and** at least 5% of the deepest venue's exit at
the widest band, measured from its own price; an absolute floor alone is too cheap to clear. The reference is the
**upper median** of the remaining venues' prices.

- A thin venue cannot set the price at all.
- With three or more qualifying venues, pushing one venue's price moves only that venue.
- An even split resolves to the higher price, which can only lower measured depth.
- **With one qualifying venue, that venue sets its own reference.** On 30 Nov 2026 this held for
  deJAAA, deJTRSY, USDGLO and SolvBTC. The figure is then what that market pays from its own
  price; it says nothing about whether the price is right.
- If no venue qualifies there is no reference and the asset's depth is **zero**.

Venues whose own price is more than 2% from the reference are reported in the notes.

USD conversion: USDC = $1. For **prices** (each venue's own price, the reference, and the
reference in XLM), XLM is taken at the mid of the XLM/USDC SDEX book. XLM **proceeds** are
not valued at that mid: they are valued at what selling them for USDC fetches (§6.1). A
one-sided XLM/USDC book fails the whole run. Other counter tokens at the price read from
their pricing pool (§3.1).

## 5. Exit on each venue

Let `r` be the reference in the venue's counter units and `floor = r × (1 − s)`, rounded up.

### 5.1 Order book

Horizon convention for selling=BASE, buying=COUNTER: a bid's `amount` is in **COUNTER**
units. Selling into a bid of (price `p`, amount `a`) raises `a` and absorbs `a / p` of BASE
(rounded up). Bids at or above the floor are taken whole; below it, bids are taken only while
the surplus already earned above the floor absorbs them, and the last one partially. Bids
priced below 1e-7 (shown as `0.0000000`) are dust and skipped.

### 5.2 Constant-product pool

With fee `f`, a sale of `dx` adds `dx' = dx (1 − f)` and returns `y dx' / (x + dx')`. Its
average price is `(1 − f) y / (x + dx')`. Requiring that to be at least the floor gives
`x + dx' ≤ (1 − f) y / floor`. A pool whose price is already below the floor contributes
nothing.

### 5.3 Quoted pool

The pool's own `estimate_swap` is simulated for a one-unit probe and twelve sale sizes
(0.05% to 80% of its counter reserve, converted at the probe price). Quotes must be
consistent: sizes rising, output never falling, average price never improving with size;
otherwise the pool is rejected. The exit is the largest **sampled** sale whose average price
is at or above the floor. Nothing is interpolated.

## 6. Combining venues

Venue exits are converted to USD and summed. A seller can split a sale across independent
venues, keeping each part within the band, so the combined average also stays within it.

### 6.1 XLM-paid venues

A sale into an SDEX/XLM book or an XLM-paired pool pays XLM. A liquidator who owes USDC must
then sell that XLM, and a large amount of XLM walks the XLM/USDC book well below its mid.
Valuing XLM proceeds at the mid would credit dollars the liquidator cannot raise: in the
[validation of 30 Nov 2026](measurements/2026-11-30-validation.md), SolvBTC's whole exit at 10% was about 2.27M XLM, which a router
converted for 9.9% less than the mid valuation.

So the XLM-paid venues of an asset are measured as **one route**: asset sold for XLM, then
that XLM sold for USDC, with the band applied to the **combined** average price:

`USDC received / asset sold >= reference × (1 − s)`.

1. The XLM/USDC SDEX book (the same read that gives the XLM mid, 200 levels) is turned into
   the book a seller of XLM fills against. An offer selling `a` USDC at `p` XLM each becomes
   a bid of `a` USDC at `1/p` USDC per XLM, rounded down.
2. For a candidate band `b ≤ s`, every XLM-paid venue's exit is taken at `b` from the
   reference in XLM, their XLM is added up, and that total is sold into the converted book,
   best bid first, rounding down. XLM the book cannot absorb counts for nothing.
3. `b` is the largest band, to the basis point, at which the converted USDC still clears
   the floor `reference × (1 − s)` (rounded up) times the asset sold. It is found by
   bisection; a band is used only after the check has passed on it.
4. Each XLM venue is reported at its exit at `b`, valued at the route's USDC per XLM
   (rounded down), so the venues sum to at most the converted USDC. A note gives `b`, the
   XLM sold, and the USDC it fetches against the mid valuation.

USDC-paid venues, and venues paid in a declared counter token (§3.1, valued at that token's
own price), keep the full band; only venues paid in XLM go through the route. Every part of the sale (each USDC venue, and the XLM
route as a whole) stays within the band on its own, so the combined average does too
(§6). The conversion is computed separately for each band and each curve point, and each
asset is assumed to have the XLM/USDC book to itself, as each asset is measured alone.

In effect the band is shared between the two sales, `(1 − asset drop) × (1 − conversion
drop) ≥ 1 − s`: the bigger the XLM exit, the more of the band the conversion uses and the
less is left for selling the asset. At 2% this costs little; at 10% and above, for assets
whose exit is mostly XLM, it is large. Measured on 30 Nov 2026:

| Asset | Band | Before (XLM at mid) | After | XLM venues sized at |
| --- | --- | --- | --- | --- |
| SolvBTC | 2% | $53,950 | $43,284 | 1.63% |
| SolvBTC | 10% | $281,113 | $161,873 | 6.05% |
| SolvBTC | 25% | $707,043 | $215,693 | 9.28% |
| AQUA | 10% | $282,596 | $214,974 | 4.48% |
| CETES | 10% | $401,957 | $401,957 | 10% (almost no XLM depth) |

Across every measured asset the totals fell by 0.6% at 2% ($5.26M to $5.23M), 2.2% at 10%
($8.59M to $8.40M) and 6.2% at 25% ($9.70M to $9.10M); almost all of it is SolvBTC and AQUA.

Only the SDEX XLM/USDC book is used for the conversion. XLM/USDC AMM pools would convert
more, so leaving them out understates (§11). If the book cannot be read or is one-sided the
run fails, as it did before for the XLM price.

Verdict at 10%: dead below $100, critical below $10K, shallow below $100K, healthy above.

## 7. Time: the published figure

A measurement runs on average every 30 minutes, at a randomized time (±25%) so nobody can
place liquidity just before a sample and pull it just after. Soroban reads rotate across
independent RPC providers. A run that could not read every pinned venue is kept but marked
incomplete and is never used as a sample: missing data is a gap, not low depth. The published figure for an asset and band is the
**minimum over the last 7 days**, and only if the last 24 hours hold at least 12 samples with
no gap longer than 2 hours (including the gap from the last sample to now). Otherwise nothing
is published. Liquidity placed just before one measurement and pulled after it can only lower
the figure.

**Slow up, fast down.** A low reading lowers the figure at once. A rise counts only once every
reading for 7 days has been at least that high, so depth has to stay in place, in public, for a
week before any cap built on it can grow.

## 7.1 Offer filters (optional, off by default)

Two per-offer filters can be applied to SDEX bids before the exit walk
(`--min-offer-age-secs`, `--max-seller-share-bps`; `orbit-core::offers`). With either on, bids
come from Horizon `/offers` (seller and last-modified ledger per offer) instead of `/order_book`.

- **Offer age:** an offer counts only after it has rested `N` seconds. Age is the ledger count
  since its last change × 5 s, a lower bound.
- **Seller concentration:** at most `s` of the counted bid depth from one account, best prices
  first.

They are off in the public figures because, measured on mainnet on 27 Nov 2026 (exit at 10%,
SDEX only):

| Setting | USTRY | CETES | TESOURO | EURC | AQUA | All SDEX |
| --- | --- | --- | --- | --- | --- | --- |
| No filter | $256K | $274K | $59K | $221K | $214K | $1.11M |
| Offers rested ≥ 1h | $256K | $0 | $54K | $167K | $7K | $0.56M |
| ≤ 50% per account | $128K | $138K | $30K | $164K | $18K | $0.56M |
| Both | $128K | $0 | $27K | $119K | $6K | $0.36M |

Active market makers reprice constantly, and repricing resets an offer's age: CETES/USDC is
one account whose every offer is under an hour old. Most RWA books are one market maker, so a
concentration cap halves them. Both filters trade real depth for resistance to patient
spoofing; an operator who wants that trade can turn them on.

## 8. Liquidation curve and collateral cap

A liquidator paid a bonus `b` acts only if it can sell the seized collateral at an average
price at most `b` below the reference. So the exit at band `b` is the most collateral that
can be liquidated on Stellar at that bonus. The curve samples that exit at 12 bands.

- Liquidatable at bonus `b`: the curve value at the largest sampled band not above `b`.
- Recommended cap: the windowed minimum (7 days, with 24h coverage rules) of that value ×
  (1 − safety margin), default margin 50%. No recommendation without a full window.

### 8.1 What lenders hold

To show the cap beside real exposure, Orbit reads how much of each measured asset sits in
pinned Blend v2 pools (`[[lender]]` in `assets.toml`):

- A pool is read only if the pinned Blend v2 pool factory confirms it deployed it
  (`is_pool`), so the pool runs Blend's own code.
- A reserve is matched to an asset by its locally derived SAC address, never by code.
- Supplied = `b_supply × b_rate / 10^12`, borrowed = `d_supply × d_rate / 10^12`, both
  rounded down. Supplied counts collateral and plain lending together, so it is an upper
  bound on collateral.
- The reserve's cash (supplied minus borrowed) must not exceed what the token contract says
  the pool holds, within 10 bps; otherwise the pool is skipped and noted.
- Valued at the same run's reference price. Borrowable = supplied × the reserve's collateral
  factor. A reserve whose supplied value exceeds the exit at the bonus is flagged: a full
  liquidation of it would not clear on Stellar.

Templar's markets (on NEAR) are read from Templar's own API, matched by pinned token ids and
labelled "reported": they cannot be verified on Stellar. Other lenders are not read.

## 9. Arithmetic

Fixed-point with 7 decimals (`i128`), the same scale as Stellar amounts. No floating point.
Every rounding is in the direction that lowers depth: amounts and outputs round down, base
absorbed and the floor round up. Overflow is an error, never a wrap.

## 10. On-chain publication

The publisher writes the windowed minimum for each asset and band to the depth oracle, with
the window's end time and sample count. Assets are named by their mainnet SAC address. The
contract rejects non-increasing timestamps, timestamps more than 60 s in the future or more
than 6 h old, negative or absurd values, and any write not signed by the publisher. Readers
should check `timestamp` and `samples` against their own limits (`fresh_depth` does the
first).

## 11. Known limits

- XLM proceeds are converted on the SDEX XLM/USDC book only (its best 200 offers). Deep
  XLM/USDC AMM pools are not yet used for the conversion, so XLM-paid depth is understated,
  most at wide bands. The reference-eligibility depth in §4 still values XLM at the mid; it
  only decides which venues may set the price, never how much is counted.
- Venues not pinned (new pools, pools against undeclared counter tokens such as AQUA and
  KPOP, three-token pools and Curve) are not counted. This
  understates depth.
- A venue paid in a counter token other than USDC or XLM is valued at that token's
  one-unit sale price. The cost of then selling a large amount of the token for USDC is not
  deducted; the 2% depth minimum on the pricing pool bounds how thin that market can be.
- Quoted pools are sampled, not solved: exit between samples is not credited.
- Depth on other chains, and redemption with the issuer, are not exit on Stellar and are not
  counted.
- The reference comes from Stellar venues only. If every Stellar venue is moved together the
  reference moves with them; the windowed minimum limits how long that can inflate depth, but it
  cannot detect a market that is wrong everywhere at once.
- The contract and publisher have not had an external audit.
- Tokens whose issuer file cannot be fetched (such as Matrixdock's XAUM) are left out on
  purpose.
- Sushi v3 quotes are sampled up to 80% of the pool's USDC; exit beyond that is not credited.
- Lender holdings cover pinned Blend v2 pools and Templar (reported, not verified) only.
- Classic Stellar AMM pools are not read: about $18K on the USDC and XLM side for measured tokens
  on 30 Nov 2026, none of it RWAs.
- Tokens with one qualifying venue have no independent reference (§4).
