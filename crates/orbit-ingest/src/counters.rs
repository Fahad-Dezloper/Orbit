//! Counter tokens other than USDC and XLM, and their USD price.
//!
//! Some pools pair a measured asset against a third token (for example Etherfuse bonds
//! against synt.tech's sUSD). Such a pool's output is only worth something in USD once that
//! token's own USD price is known, so each one is declared in a `[[counter]]` table with:
//!
//! - its identity (code and issuer, confirmed in the issuer's own stellar.toml like any
//!   measured asset), and
//! - one pinned pool of that token against USDC, which prices it.
//!
//! The price is the pricing pool's **own quote of a one-unit sale** of the token for USDC
//! (fee included, rounded down). The pricing pool gets the same verification as every other
//! pool (tokens equal the locally derived SAC ids, reports checked against token balances),
//! and must be deep enough that its price is not trivially moved: at least
//! [`MIN_PRICE_DEPTH_USD`] of USDC must be sellable into it within [`PRICE_DEPTH_BAND`] of
//! that price. Nothing is assumed: a counter whose price cannot be read, or whose pricing
//! pool is too thin, has its pools left out of every asset. The price is never hardcoded,
//! not even for a token that claims a $1 peg.

use std::collections::BTreeMap;

use orbit_core::{Band, Fx};
use serde::{Deserialize, Serialize};

use crate::error::IngestError;
use crate::pools::{read_pool_state, Counter, PoolKind, PoolSpec, PoolState, Protocol};
use crate::registry::Asset;
use crate::soroban::{SorobanRpc, Token};

/// Least USDC the pricing pool must pay, within [`PRICE_DEPTH_BAND`] of its own price, for
/// sales of the counter token. Below this the price is too cheap to move to be trusted.
pub const MIN_PRICE_DEPTH_USD: i128 = 5_000;

/// Band within which the pricing pool's depth is measured.
pub const PRICE_DEPTH_BAND: Band = Band::TWO_PCT;

/// The pool that prices a counter token in USDC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PricePool {
    pub protocol: Protocol,
    /// The pool's contract address (`C...`).
    pub contract: String,
    #[serde(default)]
    pub kind: PoolKind,
}

/// A declared counter token (`[[counter]]` in `assets.toml`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterSpec {
    /// The token's identity, confirmed by SEP-1 exactly as a measured asset is.
    #[serde(flatten)]
    pub token: Asset,
    /// Its pool against USDC, which sets its USD price.
    pub price_pool: PricePool,
}

impl CounterSpec {
    /// The pricing pool as a pool selling this token for USDC.
    pub fn price_spec(&self) -> PoolSpec {
        PoolSpec {
            asset: self.token.code.clone(),
            counter: Counter::Usdc,
            protocol: self.price_pool.protocol,
            contract: self.price_pool.contract.clone(),
            kind: self.price_pool.kind,
        }
    }

    pub fn validate(&self) -> Result<(), IngestError> {
        self.token.validate()?;
        if matches!(
            Counter::from_code(&self.token.code),
            Counter::Usdc | Counter::Xlm
        ) {
            return Err(IngestError::Registry(format!(
                "counter {}: USDC and XLM are built in and cannot be redeclared",
                self.token.code
            )));
        }
        self.price_spec().validate()
    }
}

/// A counter token's USD price for one run, or why there is none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CounterPrice {
    /// USD per unit of the token, rounded down.
    Usd(Fx),
    /// No price: the token's pools are not counted. `transient` is true when the cause is a
    /// failed read (the run is then marked incomplete), false when the market itself is the
    /// reason (too thin, or the issuer does not list the token).
    Unavailable { reason: String, transient: bool },
}

/// One counter token as resolved for a run: its identity and its price.
#[derive(Clone, Debug)]
pub struct CounterQuote {
    pub token: Asset,
    pub price: CounterPrice,
}

/// Every declared counter token for a run, by code.
pub type CounterPrices = BTreeMap<String, CounterQuote>;

/// What a run records about each counter token it priced.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterReading {
    pub code: String,
    /// Issuer account, or contract for a contract-only token.
    pub issuer: String,
    /// The pool that priced it.
    pub price_pool: String,
    /// USD per unit, if a price was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd: Option<String>,
    /// Why there is no price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl CounterReading {
    pub fn new(spec: &CounterSpec, price: &CounterPrice) -> CounterReading {
        let (usd, reason) = match price {
            CounterPrice::Usd(p) => (Some(p.to_string()), None),
            CounterPrice::Unavailable { reason, .. } => (None, Some(reason.clone())),
        };
        CounterReading {
            code: spec.token.code.clone(),
            issuer: spec.token.identity().to_string(),
            price_pool: spec.price_pool.contract.clone(),
            usd,
            reason,
        }
    }
}

/// USD per unit of the counter token from a verified read of its pricing pool, or why the
/// pool cannot price it. Pure, so the fail-closed rules can be tested without a network.
///
/// The price is the pool's own average price for a one-unit sale (fee included); the depth
/// check is the USDC raised selling into the pool within `band` of that price.
pub fn price_from_state(state: &PoolState, min_depth: Fx, band: Band) -> Result<Fx, String> {
    let (price, depth) = match state {
        PoolState::ConstantProduct(p) => {
            if p.reserve_asset.is_zero() || p.reserve_counter.is_zero() || p.fee_bps >= 10_000 {
                return Err("pricing pool is empty".into());
            }
            // Exact output of a one-unit sale: y * dx' / (x + dx'), dx' = 1 * (1 - fee).
            let keep = Fx::from_raw(i128::from(10_000 - p.fee_bps) * 1_000).map_err(s)?;
            let dx_eff = Fx::ONE.mul_down(keep).map_err(s)?;
            let new_x = p.reserve_asset.checked_add(dx_eff).map_err(s)?;
            let price = p.reserve_counter.mul_div_down(dx_eff, new_x).map_err(s)?;
            let depth = p.exit_against(price, band).map_err(s)?.counter_raised;
            (price, depth)
        }
        PoolState::Quoted(q) => {
            let price = q
                .mid()
                .map_err(|_| "pricing pool gives no quote".to_string())?;
            let depth = q.exit_against(price, band).map_err(s)?.counter_raised;
            (price, depth)
        }
    };
    if price.is_zero() {
        return Err("pricing pool quotes zero".into());
    }
    if depth < min_depth {
        return Err(format!(
            "pays only {depth} USDC within {}.{:02}% of its price (minimum {min_depth})",
            band.bps() / 100,
            band.bps() % 100
        ));
    }
    Ok(price)
}

fn s(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Reads and verifies a counter token's pricing pool and returns its USD price.
pub fn read_counter_price(rpc: &SorobanRpc, spec: &CounterSpec, usdc: &Asset) -> CounterPrice {
    let pool = spec.price_spec();
    let state = match read_pool_state(rpc, &pool, &spec.token, Token::Credit(usdc)) {
        Ok(st) => st,
        Err(e) => {
            return CounterPrice::Unavailable {
                reason: format!("price pool {} not read ({e})", pool.contract),
                transient: true,
            }
        }
    };
    let min = match Fx::from_int(MIN_PRICE_DEPTH_USD) {
        Ok(m) => m,
        Err(e) => {
            return CounterPrice::Unavailable {
                reason: e.to_string(),
                transient: false,
            }
        }
    };
    match price_from_state(&state, min, PRICE_DEPTH_BAND) {
        Ok(p) => CounterPrice::Usd(p),
        Err(reason) => CounterPrice::Unavailable {
            reason: format!("price pool {}: {reason}", pool.contract),
            transient: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_core::{CpPool, QuoteSample, QuotedPool};

    fn fx(s: &str) -> Fx {
        s.parse().unwrap()
    }

    fn min() -> Fx {
        Fx::from_int(MIN_PRICE_DEPTH_USD).unwrap()
    }

    #[test]
    fn a_deep_pool_prices_the_token_from_a_one_unit_sale() {
        // 1M sUSD against 990K USDC, 0.1% fee: one sUSD sells for just under 0.99 USDC.
        let st = PoolState::ConstantProduct(CpPool {
            reserve_asset: fx("1000000"),
            reserve_counter: fx("990000"),
            fee_bps: 10,
        });
        let p = price_from_state(&st, min(), PRICE_DEPTH_BAND).unwrap();
        assert!(p < fx("0.99") && p > fx("0.988"), "{p}");
    }

    #[test]
    fn quoted_pools_price_from_their_smallest_quote() {
        let q = QuotedPool::new(vec![
            QuoteSample {
                base_in: fx("1"),
                counter_out: fx("0.99"),
            },
            QuoteSample {
                base_in: fx("10000"),
                counter_out: fx("9890"),
            },
        ])
        .unwrap();
        let p = price_from_state(&PoolState::Quoted(q), min(), PRICE_DEPTH_BAND).unwrap();
        assert_eq!(p, fx("0.99"));
    }

    #[test]
    fn a_thin_pricing_pool_gives_no_price() {
        // The XLD/USDC pool of Nov 2026: about 272 XLD against 307 USDC.
        let st = PoolState::ConstantProduct(CpPool {
            reserve_asset: fx("271.8019994"),
            reserve_counter: fx("307.4731616"),
            fee_bps: 10,
        });
        let e = price_from_state(&st, min(), PRICE_DEPTH_BAND).unwrap_err();
        assert!(e.contains("minimum"), "{e}");
    }

    #[test]
    fn an_empty_or_unquotable_pool_gives_no_price() {
        let empty = PoolState::ConstantProduct(CpPool {
            reserve_asset: Fx::ZERO,
            reserve_counter: fx("1000000"),
            fee_bps: 10,
        });
        assert!(price_from_state(&empty, min(), PRICE_DEPTH_BAND).is_err());
        let none = PoolState::Quoted(QuotedPool::new(vec![]).unwrap());
        assert!(price_from_state(&none, min(), PRICE_DEPTH_BAND).is_err());
    }

    #[test]
    fn usdc_and_xlm_cannot_be_redeclared() {
        let spec = CounterSpec {
            token: Asset {
                code: "USDC".into(),
                issuer: "GCHW7CWI7GMIYQYFXMFJNJX5645XGWIINIAEQK3SABQO6CAYL5T7JYIH".into(),
                home_domain: "synt.tech".into(),
                name: String::new(),
                contract: None,
            },
            price_pool: PricePool {
                protocol: Protocol::Aquarius,
                contract: "CBV6LZABOAJRXHLIEKILTWBPC2AXLYVR4CGGPKZQ3PWJ5QFTPIWSWGWQ".into(),
                kind: PoolKind::Quoted,
            },
        };
        assert!(spec.validate().is_err());
        let ok = CounterSpec {
            token: Asset {
                code: "sUSD".into(),
                ..spec.token.clone()
            },
            ..spec
        };
        ok.validate().unwrap();
    }
}
