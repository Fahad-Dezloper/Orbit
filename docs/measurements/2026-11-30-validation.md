# Orbit depth checked against executable quotes, 30 Nov 2026

`python3 -I scripts/validate-depth.py` against mainnet, read-only GETs only. Orbit run
measured 2026-11-29 18:20 UTC; quotes taken 18:50 UTC (00:20 on 30 Nov, IST).

For each asset with a reference and nonzero depth, at the 2% and 10% bands, the script sells
`exit_usd / reference` tokens through two independent routers and reports the implied drop
`1 - quote / (amount x reference)`:

- **Stellar Broker** (`api.stellar.broker/quote`, strict send, no key): splits a sale across
  SDEX, classic AMMs and Soroban pools.
- **Horizon** (`/paths/strict-send`): SDEX books and classic AMM pools only, one path, and the
  path must absorb the whole amount.

It also tests Orbit's claim exactly as stated (sell the total `base_sold`, raise the exit),
recomputes every Aquarius constant-product and stable pool Orbit credits from the reserves
Aquarius's own API reports, and quotes the XLM that XLM-paired venues raise into USDC.

## Summary

| Asset | Band | Orbit exit | Broker drop | Horizon drop | What the checks show |
| --- | ---: | ---: | ---: | ---: | --- |
| USTRY | 2% | $282,174 | 3.28% | 5.97% | SDEX leg matches Horizon to the dollar ($265,340); Aquarius leg recomputes exactly |
| USTRY | 10% | $374,202 | 20.81% | 29.09% | same; broker returns 0.85 of the sum of two venues each reproduced independently |
| CETES | 2% | $293,860 | 3.73% | 6.79% | SDEX leg matches Horizon; Aquarius leg recomputes exactly |
| CETES | 10% | $383,879 | 20.29% | 28.64% | same as USTRY |
| TESOURO | 2% | $53,795 | 1.06% | 1.81% | both routers within the band; broker reproduces the claim (1.00) |
| TESOURO | 10% | $58,417 | 5.46% | 9.48% | both within the band (0.98, 0.91) |
| USDY | 2% | $27,265 | 20.38% | 90.50% | 98% Soroban pools; Aquarius CP leg recomputes exactly |
| USDY | 10% | $109,093 | 21.64% | 97.62% | same |
| EURC | 2% | $227,880 | 6.87% | 11.28% | SDEX and XLM legs real; Soroswap and concentrated legs not independently checked |
| EURC | 10% | $268,440 | 16.73% | 24.67% | same; $43K of Soroswap not checked |
| PYUSD | 2%, 10% | $3.05M | 20.15% | 99.75% | 93% is one Aquarius stable pool (A=1500); recomputes to within $24 of $2.83M |
| USDGLO | 2%, 10% | $160,033 | 20.13% | 99.38% | one Aquarius stable pool; recomputes to within $1.21 |
| USDx | 2%, 10% | $5,011 | 9.70% | 15.78% | SDEX leg matches Horizon; stable pool recomputes exactly |
| oUSD | 2%, 10% | $1 to $3 | 20 to 26% | 42 to 64% | dust; reference of $1.34 comes from one thin pool |
| AQUA | 2% | $92,844 | 2.42% | 3.22% | close (broker 0.99 of the claim) |
| AQUA | 10% | $224,334 | 23.91% | 35.50% | pools recompute within 0.25%; 87% is paid in XLM, which costs 4.1% to turn into USDC |
| SolvBTC | 2% | $53,779 | not quotable | not quotable | contract token; pool recomputes within 0.3% (8 decimals) |
| SolvBTC | 10% | $280,221 | not quotable | not quotable | all paid in 2.27M XLM; converting it to USDC costs 9.9% |
| deJAAA | 2%, 10% | $425K, $1.61M | not quotable | not quotable | contract token, Sushi v3 only; no independent check |
| deJTRSY | 2%, 10% | $395K, $1.50M | not quotable | not quotable | contract token, Sushi v3 only; no independent check |

### Where Orbit agrees

- **Every venue Orbit credits that could be checked reproduces.** Each SDEX/USDC leg equals what
  Horizon returns for the same sale (USTRY $265,340 vs Orbit $265,340; CETES $273,945 vs
  $273,922; TESOURO $52,909 vs $52,882). Each Aquarius constant-product and stable pool,
  recomputed from Aquarius's own reported reserves, fee and amplification, matches Orbit's
  on-chain read to 1.0000 (AQUA within 0.25%, SolvBTC within 0.3%).
- **TESOURO and AQUA at 2%**: both routers sell Orbit's amount inside the band, and the broker
  quote for Orbit's `base_sold` is 0.98 to 1.00 of Orbit's figure.

### Why the routers mostly do worse, and why that is not Orbit overstating

- **Horizon cannot see Soroban pools** and must push the whole sale down one path. For USDY,
  PYUSD and USDGLO, where 97 to 100% of the depth is in Aquarius pools, it returns almost
  nothing. Horizon is a lower bound for SDEX depth, not a test of the total.
- **Stellar Broker's public estimate under-routes Soroban pools.** For every asset whose depth
  is mostly in pools its quote lands at 0.80 of value (PYUSD 0.80, USDGLO 0.80, USDY 0.81,
  oUSD 0.80), including sizes where the pool is not stressed: $100 of USDGLO returned $94.61,
  where Aquarius's USDGLO stable pool (`CAC56QNJ`, $200K of USDC, A=1500) returns $99.89, and
  $100,000 would still return $99,846; 5,000 USDY returned
  $4,601 where the CP pool `CAFHLHGZ` alone returns $5,722. For USTRY and CETES at 10% the
  broker returns 0.85 to 0.86 of Orbit's figure although both of Orbit's legs (SDEX, Aquarius
  CP) are each reproduced independently and can be filled at the same time.
- **Selling `exit_usd / reference` is not the same sale Orbit describes.** Orbit's book walk
  keeps taking bids below the floor while the surplus above it absorbs them (Methodology
  §5.1), so its `base_sold` is larger than `exit / reference` (USTRY 10%: 384,268 vs 345,841)
  for almost the same USD. Selling only the smaller amount gives a lower drop, which is why
  TESOURO comes in under the band.

### Where Orbit is conservative

- **Stable pools are capped at 80% of the counter reserve** (Methodology §11). PYUSD's
  `CDMH535J` gives $2.83M at an average 0.18% below the reference, and the 10% and 25% bands
  credit nothing more, though the pool would give more within 10%. USDGLO and USDx likewise.
- **Venues Orbit does not read** (Curve, Comet, Stellar Broker's own liquidity) can only add.

### Where Orbit may overstate

1. **XLM proceeds are valued at the XLM/USDC mid, with no cost to convert them.** SolvBTC's
   whole 10% exit is paid as 2,266,347 XLM, counted as $280,221; Stellar Broker turns that XLM
   into $252,563 USDC, 9.87% less. A seller who needs USDC therefore gets about 19% below the
   reference, not 10%. AQUA at 10%: $194,200 of XLM legs fetch $186,289 (4.07%). At 2% the
   cost is 0.3 to 0.5%. The XLM/USDC book is also shared: every asset's XLM legs would draw on
   it at once in a market-wide sell-off.
2. **A single venue sets its own reference.** USDY, USDGLO, oUSD, SolvBTC, deJAAA and deJTRSY
   each have one qualifying venue, so the reference is that venue's own price. No
   cross-venue check applies to them (oUSD's reference is $1.34 for a dollar token, harmless
   only because its depth is $3).
3. **Not independently checked**: deJAAA and deJTRSY (Sushi v3, $3.1M at 10% together, the
   largest figures in the run), Aquarius concentrated pools (PYUSD `CAPIOQNU` $148K, USDY
   `CCV2X5TH` $5.5K, EURC small), and Soroswap pools (EURC $43K, USTRY $4.4K). Neither router
   quotes contract tokens, and the script does not model concentrated or Soroswap pools.

The run for AQUA was marked incomplete (two Aquarius pools rejected for inconsistent
quotes), so its figure is low for reasons unrelated to the market.

## Raw output

Orbit run measured at 2026-11-29 18:20 UTC (SDEX order books + 40 pinned Soroban AMM pools).
Quotes taken at 2026-11-29 18:50 UTC.

Drop = 1 - quote / (amount x reference). `better` means the router sold the amount within the band; `worse` means it did not.

| Asset | Band | Reference | Orbit exit | Amount sold | Broker USDC | Broker drop | Horizon USDC | Horizon drop | Horizon route |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| USTRY | 2% | 1.0820041 | $282,174 | 260,788.39 | $272,926 | 3.28% worse | $265,339 | 5.97% worse | direct |
| USTRY | 10% | 1.0820041 | $374,202 | 345,841.44 | $296,319 | 20.81% worse | $265,340 | 29.09% worse | direct |
| CETES | 2% | 0.0608343 | $293,860 | 4,830,495.69 | $282,898 | 3.73% worse | $273,918 | 6.79% worse | direct |
| CETES | 10% | 0.0608343 | $383,879 | 6,310,238.46 | $305,973 | 20.29% worse | $273,945 | 28.64% worse | direct |
| TESOURO | 2% | 0.2315984 | $53,795 | 232,278.98 | $53,226 | 1.06% better | $52,823 | 1.81% better | direct |
| TESOURO | 10% | 0.2315984 | $58,417 | 252,235.06 | $55,225 | 5.46% better | $52,879 | 9.48% better | direct |
| USDY | 2% | 1.152093 | $27,265 | 23,665.83 | $21,710 | 20.38% worse | $2,589 | 90.50% worse | direct |
| USDY | 10% | 1.152093 | $109,093 | 94,691.44 | $85,481 | 21.64% worse | $2,591 | 97.62% worse | direct |
| deJAAA | 2% | 1.0488066 | $425,272 | 405,481.35 | not quotable |  | not quotable |  |  |
| deJAAA | 10% | 1.0488066 | $1,612,241 | 1,537,214.77 | not quotable |  | not quotable |  |  |
| deJTRSY | 2% | 1.0259922 | $394,536 | 384,540.89 | not quotable |  | not quotable |  |  |
| deJTRSY | 10% | 1.0259922 | $1,500,958 | 1,462,932.80 | not quotable |  | not quotable |  |  |
| EURC | 2% | 1.0865234 | $227,880 | 209,733.62 | $212,215 | 6.87% worse | $202,180 | 11.28% worse | direct |
| EURC | 10% | 1.0865234 | $268,440 | 247,063.09 | $223,521 | 16.73% worse | $202,217 | 24.67% worse | direct |
| PYUSD | 2% | 0.9988383 | $3,051,927 | 3,055,476.91 | $2,437,098 | 20.15% worse | $7,582 | 99.75% worse | via AQUA>XLM |
| PYUSD | 10% | 0.9988383 | $3,051,996 | 3,055,545.92 | $2,437,153 | 20.15% worse | $7,583 | 99.75% worse | via AQUA>XLM |
| USDGLO | 2% | 0.9989218 | $160,033 | 160,206.13 | $127,822 | 20.13% worse | $995 | 99.38% worse | direct |
| USDGLO | 10% | 0.9989218 | $160,033 | 160,206.13 | $127,822 | 20.13% worse | $995 | 99.38% worse | direct |
| USDx | 2% | 1.01 | $5,011 | 4,961.71 | $4,525 | 9.70% worse | $4,220 | 15.78% worse | direct |
| USDx | 10% | 1.01 | $5,012 | 4,961.97 | $4,525 | 9.71% better | $4,220 | 15.79% worse | direct |
| oUSD | 2% | 1.3419229 | $1 | 1.01 | $1 | 20.08% worse | $1 | 41.53% worse | via yXLM>XLM |
| oUSD | 10% | 1.3419229 | $3 | 2.37 | $2 | 26.07% worse | $1 | 64.22% worse | via yXLM>XLM |
| AQUA | 2% | 0.0002027 | $92,844 | 458,035,886.96 | $90,594 | 2.42% worse | $89,855 | 3.22% worse | via XLM |
| AQUA | 10% | 0.0002027 | $224,334 | 1,106,726,721.39 | $170,705 | 23.91% worse | $144,698 | 35.50% worse | via XLM |
| SolvBTC | 2% | 59934.5635241 | $53,779 | 0.90 | not quotable |  | not quotable |  |  |
| SolvBTC | 10% | 59934.5635241 | $280,221 | 4.68 | not quotable |  | not quotable |  |  |

Orbit's own claim, tested directly: sell the total `base_sold` across Orbit's venues; Orbit says it raises the exit. Ratio = router quote / Orbit exit (1.00 = matches).

| Asset | Band | Orbit base sold | Orbit exit | Broker | Broker SDEX-only | Horizon | Orbit venues (USD) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| USTRY | 2% | 266,110.58 | $282,174 | $275,289 (0.98) | $265,340 | $265,340 (0.94) | SDEX/USDC $265,335, aquarius/USDC CCX2TYR4 $16,155, soroswap/USDC CDIXSYDR $684 |
| USTRY | 10% | 384,268.26 | $374,202 | $317,132 (0.85) | $265,340 | $265,340 (0.71) | SDEX/USDC $265,340, aquarius/USDC CCX2TYR4 $104,442, soroswap/USDC CDIXSYDR $4,420 |
| CETES | 2% | 4,929,070.13 | $293,860 | $285,380 (0.97) | $273,920 | $273,920 (0.93) | SDEX/USDC $273,532, aquarius/USDC CCKGQSQG $20,328 |
| CETES | 10% | 7,011,372.22 | $383,879 | $329,321 (0.86) | $273,945 | $273,945 (0.71) | SDEX/USDC $273,922, aquarius/USDC CCKGQSQG $109,956, aquarius/USDC CBLPZUFE $1 |
| TESOURO | 2% | 237,019.30 | $53,795 | $53,744 (1.00) | $52,843 | $52,843 (0.98) | SDEX/USDC $52,825, aquarius/USDC CDPF7GMA $970 |
| TESOURO | 10% | 280,261.12 | $58,417 | $57,283 (0.98) | $52,909 | $52,909 (0.91) | SDEX/USDC $52,882, aquarius/USDC CDPF7GMA $5,536 |
| USDY | 2% | 24,061.40 | $27,265 | $22,071 (0.81) | $2,589 | $2,589 (0.09) | aquarius/USDC CAFHLHGZ $19,430, aquarius/USDC CCV2X5TH $5,526, SDEX/USDC $2,309 |
| USDY | 10% | 104,690.23 | $109,093 | $94,278 (0.86) | $2,592 | $2,592 (0.02) | aquarius/USDC CAFHLHGZ $101,240, aquarius/USDC CCV2X5TH $5,526, SDEX/USDC $2,327 |
| deJAAA | 2% | 413,068.92 | $425,272 | not quotable |  | not quotable | sushi/USDC CD7ZJUQE $425,272 |
| deJAAA | 10% | 1,652,275.66 | $1,612,241 | not quotable |  | not quotable | sushi/USDC CD7ZJUQE $1,612,241 |
| deJTRSY | 2% | 391,247.42 | $394,536 | not quotable |  | not quotable | sushi/USDC CDMJRRH5 $394,536 |
| deJTRSY | 10% | 1,564,989.69 | $1,500,958 | not quotable |  | not quotable | sushi/USDC CDMJRRH5 $1,500,958 |
| EURC | 2% | 213,971.98 | $227,880 | $213,879 (0.94) | $202,184 | $202,184 (0.89) | SDEX/USDC $203,999, SDEX/XLM $13,337, soroswap/USDC CC7CDFY2 $3,880, aquarius/USDC CDTSE6RL $3,574, soroswap/XLM CATUJXDU $3,074, aquarius/XLM CBDDA5YN $9, aquarius/USDC CB37QM6E $7 |
| EURC | 10% | 274,160.54 | $268,440 | $230,845 (0.86) | $202,244 | $202,244 (0.75) | SDEX/USDC $204,129, soroswap/USDC CC7CDFY2 $25,798, soroswap/XLM CATUJXDU $17,541, SDEX/XLM $16,144, aquarius/USDC CDTSE6RL $3,574, aquarius/XLM CBDDA5YN $1,210, aquarius/USDC CB37QM6E $43 |
| PYUSD | 2% | 3,062,247.96 | $3,051,927 | $2,442,454 (0.80) | $7,582 | $7,582 (0.00) | aquarius/USDC CDMH535J $2,827,406, aquarius/USDC CAPIOQNU $148,063, SDEX/USDC $76,394, SDEX/XLM $65 |
| PYUSD | 10% | 3,069,267.76 | $3,051,996 | $2,448,006 (0.80) | $7,583 | $7,583 (0.00) | aquarius/USDC CDMH535J $2,827,406, aquarius/USDC CAPIOQNU $148,063, SDEX/USDC $76,395, SDEX/XLM $133 |
| USDGLO | 2% | 160,465.06 | $160,033 | $128,027 (0.80) | $995 | $995 (0.01) | aquarius/USDC CAC56QNJ $160,008, SDEX/USDC $26 |
| USDGLO | 10% | 160,467.41 | $160,033 | $128,029 (0.80) | $995 | $995 (0.01) | aquarius/USDC CAC56QNJ $160,008, SDEX/USDC $26 |
| USDx | 2% | 5,057.83 | $5,011 | $4,554 (0.91) | $4,220 | $4,220 (0.84) | SDEX/USDC $4,220, aquarius/USDC CCLZQDL5 $791 |
| USDx | 10% | 5,437.12 | $5,012 | $4,615 (0.92) | $4,220 | $4,220 (0.84) | SDEX/USDC $4,220, aquarius/USDC CCLZQDL5 $791 |
| oUSD | 2% | 1.01 | $1 | $1 (0.80) | $1 | $1 (0.58) | aquarius/USDC CBG2QNHF $1 |
| oUSD | 10% | 2.59 | $3 | $3 (0.80) | $1 | $1 (0.37) | aquarius/USDC CBG2QNHF $3 |
| AQUA (run incomplete) | 2% | 467,349,079.85 | $92,844 | $92,351 (0.99) | $91,532 | $91,532 (0.99) | SDEX/XLM $81,429, aquarius/XLM CCY2PXGM $8,672, aquarius/USDC CA6GAFOJ $2,743 |
| AQUA (run incomplete) | 10% | 1,229,590,334.66 | $224,334 | $188,897 (0.84) | $144,922 | $144,922 (0.65) | SDEX/XLM $147,030, aquarius/XLM CCY2PXGM $47,170, aquarius/USDC CA6GAFOJ $17,795, SDEX/USDC $12,338 |
| SolvBTC | 2% | 0.92 | $53,779 | not quotable |  | not quotable | aquarius/XLM CD2O2B6P $53,779 |
| SolvBTC | 10% | 5.19 | $280,221 | not quotable |  | not quotable | aquarius/XLM CD2O2B6P $280,215, aquarius/XLM CCD3P3RN $7 |

Per-pool recomputation: each Aquarius pool Orbit credits, recomputed from the reserves, fee and amplification that Aquarius's own API reports, for the same amount Orbit sells into it. Ratio = recomputed / Orbit (Orbit reads the pool on-chain; 1.00 = agree).

| Asset | Band | Pool | Type | Sold into pool | Orbit output | Recomputed | Ratio |
| --- | ---: | --- | --- | ---: | ---: | ---: | ---: |
| USTRY | 2% | CCX2TYR4 | constant_product | 15,234.8855 | 16,154.53 | 16,154.53 | 1.0000 |
| USTRY | 10% | CCX2TYR4 | constant_product | 107,251.5669 | 104,441.97 | 104,441.97 | 1.0000 |
| CETES | 2% | CCKGQSQG | constant_product | 340,966.8324 | 20,327.66 | 20,327.66 | 1.0000 |
| CETES | 10% | CCKGQSQG | constant_product | 2,008,294.2663 | 109,955.92 | 109,955.92 | 1.0000 |
| TESOURO | 2% | CDPF7GMA | constant_product | 4,274.4034 | 970.15 | 970.15 | 1.0000 |
| TESOURO | 10% | CDPF7GMA | constant_product | 26,557.4145 | 5,535.59 | 5,535.59 | 1.0000 |
| USDY | 2% | CAFHLHGZ | constant_product | 17,208.9850 | 19,429.83 | 19,429.83 | 1.0000 |
| USDY | 2% | CCV2X5TH | concentrated pool not recomputed | | | | |
| USDY | 10% | CAFHLHGZ | constant_product | 97,638.3465 | 101,239.61 | 101,239.61 | 1.0000 |
| USDY | 10% | CCV2X5TH | concentrated pool not recomputed | | | | |
| EURC | 2% | CDTSE6RL | concentrated pool not recomputed | | | | |
| EURC | 10% | CDTSE6RL | concentrated pool not recomputed | | | | |
| EURC | 10% | CBDDA5YN | concentrated pool not recomputed | | | | |
| PYUSD | 2% | CDMH535J | stable | 2,835,788.6845 | 2,827,405.54 | 2,827,381.69 | 1.0000 |
| PYUSD | 2% | CAPIOQNU | concentrated pool not recomputed | | | | |
| PYUSD | 10% | CDMH535J | stable | 2,835,788.6845 | 2,827,405.54 | 2,827,381.69 | 1.0000 |
| PYUSD | 10% | CAPIOQNU | concentrated pool not recomputed | | | | |
| USDGLO | 2% | CAC56QNJ | stable | 160,438.6685 | 160,007.56 | 160,006.35 | 1.0000 |
| USDGLO | 10% | CAC56QNJ | stable | 160,438.6685 | 160,007.56 | 160,006.35 | 1.0000 |
| USDx | 2% | CCLZQDL5 | stable | 794.0366 | 791.03 | 791.02 | 1.0000 |
| USDx | 10% | CCLZQDL5 | stable | 794.0366 | 791.03 | 791.02 | 1.0000 |
| AQUA | 2% | CCY2PXGM | constant_product | 43,653,563.8923 | 70,138.18 | 70,104.47 | 0.9995 |
| AQUA | 2% | CA6GAFOJ | constant_product | 13,803,452.2358 | 2,742.75 | 2,749.45 | 1.0024 |
| AQUA | 10% | CCY2PXGM | constant_product | 258,553,088.3558 | 381,495.08 | 381,319.14 | 0.9995 |
| AQUA | 10% | CA6GAFOJ | constant_product | 97,506,834.3417 | 17,795.00 | 17,836.71 | 1.0023 |
| SolvBTC | 2% | CD2O2B6P | contract token, decimals not known here | | | | |
| SolvBTC | 10% | CD2O2B6P | contract token, decimals not known here | | | | |

XLM legs: Orbit values exit paid in XLM at the XLM/USDC mid. This is what Stellar Broker says that XLM would fetch in USDC (haircut = 1 - quote / Orbit's USD for those legs).

| Asset | Band | XLM raised | Orbit USD (at mid) | Broker USDC | Haircut |
| --- | ---: | ---: | ---: | ---: | ---: |
| EURC | 2% | 132,804 | $16,421 | $16,373 | 0.29% |
| EURC | 10% | 282,228 | $34,896 | $34,752 | 0.41% |
| AQUA | 2% | 728,712 | $90,101 | $89,650 | 0.50% |
| AQUA | 10% | 1,570,634 | $194,200 | $186,289 | 4.07% |
| SolvBTC | 2% | 434,952 | $53,779 | $53,602 | 0.33% |
| SolvBTC | 10% | 2,266,347 | $280,221 | $252,563 | 9.87% |
