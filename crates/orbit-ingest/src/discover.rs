//! Finds on-chain AMM pools that hold a registered asset and reports the ones not pinned in
//! `assets.toml`, so an operator can decide whether to pin them.
//!
//! Everything here is read-only: pool lists, tokens and balances come from simulated calls
//! (`simulateTransaction`), never from a submitted transaction. Four sources are enumerated:
//!
//! - the **Aquarius** router: every token set (`get_tokens_sets_count`,
//!   `get_pools_for_tokens_range`);
//! - the **Soroswap** factory: every pair (`all_pairs_length`, `all_pairs`, then each pair's
//!   `token_0` and `token_1`);
//! - the **Sushi v3** factory: `get_pool(asset, counter, fee)` for each registered asset
//!   against USDC and XLM at the standard fee tiers (the factory has no pool list);
//! - the **Curve** factory: every registration (`pool_count`, `pool_registration`).
//!
//! Tokens are matched by contract address only (the locally derived SAC id of a classic
//! asset, or a contract token's pinned id), never by code. What a pool holds is read from the
//! token contracts' own `balance`, so a pool cannot report a size it does not have. USD values
//! are estimates: USDC counts as $1, XLM at the SDEX price, and other tokens at the price
//! implied by their deepest constant-product pool against a priced token. They are a guide for
//! deciding what to pin, not a measurement.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use orbit_core::Fx;
use serde::Serialize;
use stellar_xdr::{ContractId, Hash, ScAddress, ScVal, UInt128Parts};

use crate::error::IngestError;
use crate::pools::{held_balance, Counter, PoolKind, PoolSpec, Protocol};
use crate::registry::Registry;
use crate::soroban::{self, SorobanRpc, Token};

/// Aquarius AMM router on mainnet (the `Router` every Aquarius pool stores).
pub const AQUARIUS_ROUTER: &str = "CBQDHNBFBZYE4MKPWBSJOPIYLW4SFSXAXUTSXJN76GNKYVYPCKWC6QUK";
/// Soroswap factory on mainnet (the `factory()` of every Soroswap pair).
pub const SOROSWAP_FACTORY: &str = "CA4HEQTL2WPEUYKYKCDOHCDNIV4QHNJ7EL4J4NQ6VADP7SYHVRYZ7AW2";
/// Sushi v3 factory on mainnet (the `factory()` of the pinned Sushi pools).
pub const SUSHI_FACTORY: &str = "CD3KRKGDRVWPXVB3VXLUMQKMX6XZ6Q2H334IVZD4XXNAMKSRVQL5GLYF";
/// Curve on Stellar pool factory on mainnet.
pub const CURVE_FACTORY: &str = "CC2DWZ5RDSC5BZKEDQ5BABNUATX5EFJ4GCOENDXULEDVBHH2OKXFKYS5";

/// Uniswap-v3 fee tiers (hundredths of a basis point) tried against the Sushi factory.
pub const SUSHI_FEE_TIERS: [u32; 4] = [100, 500, 3_000, 10_000];

/// Token sets read per Aquarius page. Each set carries a few pools, so a page stays far
/// below the RPC client's return-value size limit.
const AQUARIUS_PAGE: u128 = 10;

/// Worker threads per source. The RPC client caps requests in flight on its own, so this
/// only keeps that cap busy.
const WORKERS: usize = 8;

/// Default USD value below which an unpinned pool is counted as dust rather than listed.
pub const DEFAULT_MIN_USD: i128 = 1_000;

/// A pool source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Aquarius,
    Soroswap,
    Sushi,
    Curve,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Aquarius => "aquarius",
            Source::Soroswap => "soroswap",
            Source::Sushi => "sushi",
            Source::Curve => "curve",
        }
    }
}

/// A pool found by a source, before its balances are read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub source: Source,
    pub contract: String,
    pub tokens: Vec<String>,
    /// Token decimals, when the source reports them (Curve).
    pub decimals: Option<Vec<u32>>,
}

/// What one source returned.
#[derive(Clone, Debug, Serialize)]
pub struct SourceReport {
    pub source: Source,
    pub contract: String,
    /// Entries the source listed (token sets, pairs, lookups or registrations).
    pub scanned: usize,
    /// Pools holding at least one registered asset.
    pub matched: usize,
    /// Entries that could not be read.
    pub failed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One token a pool holds.
#[derive(Clone, Debug, Serialize)]
pub struct Holding {
    pub token: String,
    pub symbol: String,
    pub amount: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usd: Option<String>,
}

/// How a found pool was classified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Pinned in `assets.toml`.
    Pinned,
    /// Not pinned and holds at least the minimum value (or cannot be fully priced).
    New,
    /// Not pinned and worth less than the minimum, as far as its holdings can be priced.
    Dust,
    /// Not pinned and holds none of at least one of its tokens.
    Empty,
}

/// A pool holding a registered asset.
#[derive(Clone, Debug, Serialize)]
pub struct FoundPool {
    pub protocol: Source,
    pub contract: String,
    pub pool_type: String,
    /// Codes of the registered assets it holds.
    pub assets: Vec<String>,
    pub holdings: Vec<Holding>,
    /// Sum of the holdings that could be priced.
    pub tvl_usd: String,
    /// False when at least one holding could not be priced, so `tvl_usd` is a lower bound.
    pub tvl_complete: bool,
    pub status: Status,
    /// The `[[pool]]` entry that would pin it, when Orbit can measure it today.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<PoolSpec>,
    /// Why it cannot be pinned today, otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_measurable: Option<String>,
}

/// The result of a discovery run.
#[derive(Clone, Debug, Serialize)]
pub struct Discovery {
    pub xlm_usd: String,
    pub min_usd: String,
    pub registered_tokens: usize,
    pub sources: Vec<SourceReport>,
    /// Unpinned pools worth at least `min_usd`, largest first.
    pub new_pools: Vec<FoundPool>,
    /// How many pinned pools a source found.
    pub pinned_found: usize,
    /// Pinned pools no source listed (they may have moved, or their source is not scanned).
    pub pinned_not_found: Vec<String>,
    /// Unpinned pools holding none of one of their tokens.
    pub empty: usize,
    /// Unpinned pools worth less than `min_usd`, as far as their holdings can be priced.
    pub dust: usize,
    /// Pools whose balances could not be read.
    pub unreadable: Vec<String>,
}

impl Discovery {
    /// New pools Orbit could measure today (what `--fail-on-new` fails on).
    pub fn new_measurable(&self) -> usize {
        self.new_pools.iter().filter(|p| p.pin.is_some()).count()
    }
}

// ------------------------------------------------------------------ helpers

fn bad(what: &str, reason: impl ToString) -> IngestError {
    IngestError::BadResponse {
        url: what.to_string(),
        reason: reason.to_string(),
    }
}

fn address_arg(c: &str) -> Result<ScVal, IngestError> {
    Ok(ScVal::Address(ScAddress::Contract(ContractId(Hash(
        soroban::parse_contract(c)?,
    )))))
}

fn u128_arg(n: u128) -> ScVal {
    ScVal::U128(UInt128Parts {
        hi: (n >> 64) as u64,
        lo: n as u64,
    })
}

fn as_u128(v: &ScVal) -> Result<u128, IngestError> {
    match v {
        ScVal::U128(p) => Ok((u128::from(p.hi) << 64) | u128::from(p.lo)),
        _ => Err(bad("ScVal", "expected u128")),
    }
}

/// An `Option<Address>`: `None` is returned as `Void`.
pub fn optional_contract(v: &ScVal) -> Result<Option<String>, IngestError> {
    match v {
        ScVal::Void => Ok(None),
        other => soroban::contract_address(other).map(Some),
    }
}

fn map_field<'a>(v: &'a ScVal, key: &str) -> Option<&'a ScVal> {
    let ScVal::Map(Some(m)) = v else {
        return None;
    };
    m.iter()
        .find(|e| matches!(&e.key, ScVal::Symbol(s) if s.to_string() == key))
        .map(|e| &e.val)
}

/// An Aquarius token set and the pools for it: `(tokens, pools)`.
pub type TokenSet = (Vec<String>, Vec<String>);

/// One page of the Aquarius router's `get_pools_for_tokens_range`:
/// `Vec<(Vec<Address> tokens, Map<BytesN<32>, Address> pools)>`, as `(tokens, pools)`.
pub fn parse_aquarius_page(v: &ScVal) -> Result<Vec<TokenSet>, IngestError> {
    let ScVal::Vec(Some(sets)) = v else {
        return Err(bad("aquarius page", "expected a vector"));
    };
    sets.iter()
        .map(|set| {
            let ScVal::Vec(Some(pair)) = set else {
                return Err(bad("aquarius page", "expected a (tokens, pools) tuple"));
            };
            let (Some(tokens), Some(pools), 2) = (pair.first(), pair.get(1), pair.len()) else {
                return Err(bad("aquarius page", "expected a (tokens, pools) tuple"));
            };
            let tokens = soroban::contract_addresses(tokens)?;
            let ScVal::Map(Some(m)) = pools else {
                return Err(bad("aquarius page", "expected a pool map"));
            };
            let pools = m
                .iter()
                .map(|e| soroban::contract_address(&e.val))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((tokens, pools))
        })
        .collect()
}

/// A Curve factory `pool_registration`: `None` when the slot is empty, otherwise the pool,
/// its coins and their decimals.
pub fn parse_curve_registration(v: &ScVal) -> Result<Option<Candidate>, IngestError> {
    if matches!(v, ScVal::Void) {
        return Ok(None);
    }
    let pool = map_field(v, "pool")
        .ok_or_else(|| bad("curve registration", "no pool"))
        .and_then(soroban::contract_address)?;
    let coins = map_field(v, "coins")
        .ok_or_else(|| bad("curve registration", "no coins"))
        .and_then(soroban::contract_addresses)?;
    let decimals = match map_field(v, "coin_decimals") {
        Some(ScVal::Vec(Some(d))) => d
            .iter()
            .map(soroban::as_u32)
            .collect::<Result<Vec<u32>, _>>()?,
        _ => return Err(bad("curve registration", "no coin_decimals")),
    };
    if decimals_len_mismatch(&coins, &decimals) {
        return Err(bad(
            "curve registration",
            "coins and decimals differ in length",
        ));
    }
    Ok(Some(Candidate {
        source: Source::Curve,
        contract: pool,
        tokens: coins,
        decimals: Some(decimals),
    }))
}

fn decimals_len_mismatch(coins: &[String], decimals: &[u32]) -> bool {
    coins.len() != decimals.len()
}

/// Converts a token amount in its own smallest units to [`Fx`] (7 decimals), rounding down.
pub fn to_fx(raw: i128, decimals: u32) -> Result<Fx, IngestError> {
    let scaled = if decimals >= 7 {
        let d = 10i128
            .checked_pow(decimals - 7)
            .ok_or_else(|| bad("decimals", format!("{decimals} decimals")))?;
        raw / d
    } else {
        raw.checked_mul(10i128.pow(7 - decimals))
            .ok_or_else(|| bad("amount", "overflows"))?
    };
    Fx::from_raw(scaled).map_err(IngestError::from)
}

/// Runs `f` over `items` on up to `workers` threads, keeping order.
fn par_map<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    f: impl Fn(&T) -> Result<R, IngestError> + Sync,
) -> Vec<Result<R, IngestError>> {
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<Result<R, IngestError>>>> =
        items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..workers.clamp(1, items.len().max(1)) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                let r = f(item);
                if let Some(Ok(mut slot)) = slots.get(i).map(|m| m.lock()) {
                    *slot = Some(r);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|m| {
            m.into_inner()
                .ok()
                .flatten()
                .unwrap_or_else(|| Err(bad("worker", "panicked")))
        })
        .collect()
}

// ------------------------------------------------------------------ sources

/// Which token addresses count, by contract address.
pub struct Tokens {
    /// Registered asset contract address to its code.
    pub registered: HashMap<String, String>,
    pub usdc: String,
    pub xlm: String,
}

impl Tokens {
    pub fn from_registry(reg: &Registry, passphrase: &str) -> Result<Tokens, IngestError> {
        let mut registered = HashMap::new();
        for a in &reg.assets {
            registered.insert(a.token_address(passphrase)?, a.code.clone());
        }
        Ok(Tokens {
            registered,
            usdc: soroban::sac_address(Token::Credit(&reg.usdc), passphrase)?,
            xlm: soroban::sac_address(Token::Native, passphrase)?,
        })
    }

    pub fn holds_registered(&self, tokens: &[String]) -> bool {
        tokens.iter().any(|t| self.registered.contains_key(t))
    }

    /// A known label for a token, if it is registered, USDC or XLM.
    pub fn known_label(&self, token: &str) -> Option<String> {
        if token == self.usdc {
            Some("USDC".into())
        } else if token == self.xlm {
            Some("XLM".into())
        } else {
            self.registered.get(token).cloned()
        }
    }
}

type SourceResult = (SourceReport, Vec<Candidate>);

fn report(source: Source, contract: &str) -> SourceReport {
    SourceReport {
        source,
        contract: contract.to_string(),
        scanned: 0,
        matched: 0,
        failed: 0,
        error: None,
    }
}

fn finish(mut r: SourceReport, found: Vec<Candidate>) -> SourceResult {
    r.matched = found.len();
    (r, found)
}

fn aquarius(rpc: &SorobanRpc, tokens: &Tokens) -> Result<SourceResult, IngestError> {
    let mut r = report(Source::Aquarius, AQUARIUS_ROUTER);
    let count = as_u128(&rpc.read(AQUARIUS_ROUTER, "get_tokens_sets_count", vec![])?)?;
    let starts: Vec<u128> = (0..count).step_by(AQUARIUS_PAGE as usize).collect();
    let pages = par_map(&starts, WORKERS, |&start| {
        let end = (start + AQUARIUS_PAGE).min(count);
        parse_aquarius_page(&rpc.read(
            AQUARIUS_ROUTER,
            "get_pools_for_tokens_range",
            vec![u128_arg(start), u128_arg(end)],
        )?)
    });
    let mut found = Vec::new();
    for page in pages {
        match page {
            Ok(sets) => {
                r.scanned += sets.len();
                for (set_tokens, pools) in sets {
                    if !tokens.holds_registered(&set_tokens) {
                        continue;
                    }
                    for p in pools {
                        found.push(Candidate {
                            source: Source::Aquarius,
                            contract: p,
                            tokens: set_tokens.clone(),
                            decimals: None,
                        });
                    }
                }
            }
            Err(_) => r.failed += 1,
        }
    }
    Ok(finish(r, found))
}

fn soroswap(rpc: &SorobanRpc, tokens: &Tokens) -> Result<SourceResult, IngestError> {
    let mut r = report(Source::Soroswap, SOROSWAP_FACTORY);
    let len = soroban::as_u32(&rpc.read(SOROSWAP_FACTORY, "all_pairs_length", vec![])?)?;
    let ns: Vec<u32> = (0..len).collect();
    let pairs = par_map(&ns, WORKERS, |&n| {
        let pair = soroban::contract_address(&rpc.read(
            SOROSWAP_FACTORY,
            "all_pairs",
            vec![ScVal::U32(n)],
        )?)?;
        let t0 = soroban::contract_address(&rpc.read(&pair, "token_0", vec![])?)?;
        let t1 = soroban::contract_address(&rpc.read(&pair, "token_1", vec![])?)?;
        Ok(Candidate {
            source: Source::Soroswap,
            contract: pair,
            tokens: vec![t0, t1],
            decimals: None,
        })
    });
    let mut found = Vec::new();
    for p in pairs {
        r.scanned += 1;
        match p {
            Ok(c) if tokens.holds_registered(&c.tokens) => found.push(c),
            Ok(_) => {}
            Err(_) => r.failed += 1,
        }
    }
    Ok(finish(r, found))
}

fn sushi(rpc: &SorobanRpc, tokens: &Tokens) -> Result<SourceResult, IngestError> {
    let mut r = report(Source::Sushi, SUSHI_FACTORY);
    let mut assets: Vec<&String> = tokens.registered.keys().collect();
    assets.sort();
    let mut lookups = Vec::new();
    for a in assets {
        for counter in [&tokens.usdc, &tokens.xlm] {
            for fee in SUSHI_FEE_TIERS {
                lookups.push((a.clone(), counter.clone(), fee));
            }
        }
    }
    let results = par_map(&lookups, WORKERS, |(a, c, fee)| {
        let v = rpc.read(
            SUSHI_FACTORY,
            "get_pool",
            vec![address_arg(a)?, address_arg(c)?, ScVal::U32(*fee)],
        )?;
        Ok(optional_contract(&v)?.map(|pool| Candidate {
            source: Source::Sushi,
            contract: pool,
            tokens: vec![a.clone(), c.clone()],
            decimals: None,
        }))
    });
    let mut found = Vec::new();
    for res in results {
        r.scanned += 1;
        match res {
            Ok(Some(c)) => found.push(c),
            Ok(None) => {}
            Err(_) => r.failed += 1,
        }
    }
    Ok(finish(r, found))
}

fn curve(rpc: &SorobanRpc, tokens: &Tokens) -> Result<SourceResult, IngestError> {
    let mut r = report(Source::Curve, CURVE_FACTORY);
    let count = soroban::as_u32(&rpc.read(CURVE_FACTORY, "pool_count", vec![])?)?;
    let idx: Vec<u32> = (0..count).collect();
    let regs = par_map(&idx, WORKERS, |&i| {
        parse_curve_registration(&rpc.read(
            CURVE_FACTORY,
            "pool_registration",
            vec![ScVal::U32(i)],
        )?)
    });
    let mut found = Vec::new();
    for reg in regs {
        r.scanned += 1;
        match reg {
            Ok(Some(c)) if tokens.holds_registered(&c.tokens) => found.push(c),
            Ok(_) => {}
            Err(_) => r.failed += 1,
        }
    }
    Ok(finish(r, found))
}

/// Lists every candidate pool from all four sources, read concurrently. A source that fails
/// outright is reported with its error and contributes nothing.
pub fn list_candidates(rpc: &SorobanRpc, tokens: &Tokens) -> (Vec<SourceReport>, Vec<Candidate>) {
    type SourceFn = fn(&SorobanRpc, &Tokens) -> Result<SourceResult, IngestError>;
    let sources: [(Source, &str, SourceFn); 4] = [
        (Source::Aquarius, AQUARIUS_ROUTER, aquarius),
        (Source::Soroswap, SOROSWAP_FACTORY, soroswap),
        (Source::Sushi, SUSHI_FACTORY, sushi),
        (Source::Curve, CURVE_FACTORY, curve),
    ];
    let results: Vec<SourceResult> = std::thread::scope(|s| {
        let handles: Vec<_> = sources
            .iter()
            .map(|&(src, addr, f)| (src, addr, s.spawn(move || f(rpc, tokens))))
            .collect();
        handles
            .into_iter()
            .map(|(src, addr, h)| {
                match h
                    .join()
                    .unwrap_or_else(|_| Err(bad(src.name(), "panicked")))
                {
                    Ok(res) => res,
                    Err(e) => {
                        let mut r = report(src, addr);
                        r.error = Some(e.to_string());
                        (r, Vec::new())
                    }
                }
            })
            .collect()
    });
    let mut reports = Vec::new();
    let mut seen = HashSet::new();
    let mut all = Vec::new();
    for (r, cands) in results {
        reports.push(r);
        for c in cands {
            if seen.insert(c.contract.clone()) {
                all.push(c);
            }
        }
    }
    (reports, all)
}

// ------------------------------------------------------------------ classification

/// A candidate with its balances read, in [`Fx`] units of each token.
#[derive(Clone, Debug)]
pub struct ReadPool {
    pub candidate: Candidate,
    pub pool_type: String,
    pub amounts: Vec<Fx>,
}

/// Rounds of price propagation: a token priced in round one (say AQUA, from AQUA/XLM) can
/// price a token paired only with it (say sUSD, from AQUA/sUSD) in round two.
pub const PRICE_ROUNDS: usize = 3;

/// USD prices for USDC and XLM, extended with the price each other token implies in its
/// deepest two-token constant-product pool against an already priced token, repeated for
/// [`PRICE_ROUNDS`] rounds. Estimates only: a pool's balance ratio is its own price.
pub fn implied_prices(pools: &[ReadPool], tokens: &Tokens, xlm_usd: Fx) -> HashMap<String, Fx> {
    let mut prices = HashMap::new();
    prices.insert(tokens.usdc.clone(), Fx::ONE);
    prices.insert(tokens.xlm.clone(), xlm_usd);
    for _ in 0..PRICE_ROUNDS {
        let found = implied_round(pools, &prices);
        if found.is_empty() {
            break;
        }
        prices.extend(found);
    }
    prices
}

/// One round of [`implied_prices`]: prices for tokens not yet in `known`.
fn implied_round(pools: &[ReadPool], known: &HashMap<String, Fx>) -> HashMap<String, Fx> {
    // token -> (priced side USD, implied price)
    let mut best: HashMap<String, (Fx, Fx)> = HashMap::new();
    for p in pools {
        if p.pool_type != "constant_product" || p.candidate.tokens.len() != 2 {
            continue;
        }
        for (i, j) in [(0usize, 1usize), (1, 0)] {
            let (Some(priced), Some(other)) =
                (p.candidate.tokens.get(i), p.candidate.tokens.get(j))
            else {
                continue;
            };
            let (Some(&price), false) = (known.get(priced), known.contains_key(other)) else {
                continue;
            };
            let (Some(&a_priced), Some(&a_other)) = (p.amounts.get(i), p.amounts.get(j)) else {
                continue;
            };
            if a_other.is_zero() {
                continue;
            }
            let Ok(side_usd) = a_priced.mul_down(price) else {
                continue;
            };
            let Ok(implied) = side_usd.div_down(a_other) else {
                continue;
            };
            if !side_usd.is_zero() && best.get(other).is_none_or(|(usd, _)| side_usd > *usd) {
                best.insert(other.clone(), (side_usd, implied));
            }
        }
    }
    best.into_iter().map(|(t, (_, price))| (t, price)).collect()
}

/// The `[[pool]]` entry that would pin this pool, or why Orbit cannot measure it today.
pub fn pin_suggestion(
    pool: &ReadPool,
    tokens: &Tokens,
    labels: &HashMap<String, String>,
) -> Result<PoolSpec, String> {
    let c = &pool.candidate;
    if c.tokens.len() != 2 {
        return Err(format!("{}-token pool", c.tokens.len()));
    }
    let (protocol, kind) = match (c.source, pool.pool_type.as_str()) {
        (Source::Aquarius, "constant_product") => (Protocol::Aquarius, PoolKind::ConstantProduct),
        (Source::Aquarius, "concentrated" | "stable") => (Protocol::Aquarius, PoolKind::Quoted),
        (Source::Aquarius, other) => return Err(format!("Aquarius pool type {other:?}")),
        (Source::Soroswap, _) => (Protocol::Soroswap, PoolKind::ConstantProduct),
        (Source::Sushi, _) => (Protocol::Sushi, PoolKind::Quoted),
        (Source::Curve, _) => return Err("Curve pools are not measured yet".into()),
    };
    let counter_of = |t: &str| {
        if t == tokens.usdc {
            Some(Counter::Usdc)
        } else if t == tokens.xlm {
            Some(Counter::Xlm)
        } else {
            None
        }
    };
    for (i, j) in [(0usize, 1usize), (1, 0)] {
        let (Some(a), Some(b)) = (c.tokens.get(i), c.tokens.get(j)) else {
            continue;
        };
        if let (Some(code), Some(counter)) = (tokens.registered.get(a), counter_of(b)) {
            return Ok(PoolSpec {
                asset: code.clone(),
                counter,
                protocol,
                contract: c.contract.clone(),
                kind,
            });
        }
    }
    let label = |t: &String| labels.get(t).cloned().unwrap_or_else(|| short(t));
    Err(format!(
        "pairs {} with {}; only USDC and XLM counters are measured",
        label(&c.tokens[0]),
        label(&c.tokens[1])
    ))
}

/// The first and last characters of a contract address.
pub fn short(addr: &str) -> String {
    match (addr.get(..5), addr.get(addr.len().saturating_sub(4)..)) {
        (Some(a), Some(b)) if addr.len() > 12 => format!("{a}..{b}"),
        _ => addr.to_string(),
    }
}

/// Classifies read pools into the discovery result.
pub fn classify(
    reads: Vec<ReadPool>,
    reg: &Registry,
    tokens: &Tokens,
    labels: &HashMap<String, String>,
    xlm_usd: Fx,
    min_usd: Fx,
) -> (Vec<FoundPool>, usize, usize, usize) {
    let prices = implied_prices(&reads, tokens, xlm_usd);
    let pinned: HashSet<&str> = reg.pools.iter().map(|p| p.contract.as_str()).collect();
    let mut new_pools = Vec::new();
    let (mut pinned_found, mut empty, mut dust) = (0, 0, 0);
    for p in reads {
        let mut tvl = Fx::ZERO;
        let mut complete = true;
        let mut holdings = Vec::new();
        for (t, &amount) in p.candidate.tokens.iter().zip(&p.amounts) {
            let usd = prices.get(t).and_then(|&pr| amount.mul_down(pr).ok());
            match usd {
                Some(u) => tvl = tvl.checked_add(u).unwrap_or(tvl),
                None => complete = false,
            }
            holdings.push(Holding {
                token: t.clone(),
                symbol: labels.get(t).cloned().unwrap_or_else(|| short(t)),
                amount: amount.to_string(),
                usd: usd.map(|u| u.to_string()),
            });
        }
        let is_empty = p.amounts.iter().any(|a| a.is_zero());
        let status = if pinned.contains(p.candidate.contract.as_str()) {
            Status::Pinned
        } else if is_empty {
            Status::Empty
        } else if tvl < min_usd && (complete || !tvl.is_zero()) {
            // Worth less than the minimum as far as it can be priced. A pool in which nothing
            // can be priced stays listed: its size is unknown.
            Status::Dust
        } else {
            Status::New
        };
        match status {
            Status::Pinned => pinned_found += 1,
            Status::Empty => empty += 1,
            Status::Dust => dust += 1,
            Status::New => {
                let (pin, not_measurable) = match pin_suggestion(&p, tokens, labels) {
                    Ok(spec) => (Some(spec), None),
                    Err(why) => (None, Some(why)),
                };
                let mut assets: Vec<String> = p
                    .candidate
                    .tokens
                    .iter()
                    .filter_map(|t| tokens.registered.get(t).cloned())
                    .collect();
                assets.dedup();
                new_pools.push((
                    tvl,
                    FoundPool {
                        protocol: p.candidate.source,
                        contract: p.candidate.contract,
                        pool_type: p.pool_type,
                        assets,
                        holdings,
                        tvl_usd: tvl.to_string(),
                        tvl_complete: complete,
                        status,
                        pin,
                        not_measurable,
                    },
                ));
            }
        }
    }
    new_pools.sort_by_key(|p| std::cmp::Reverse(p.0));
    (
        new_pools.into_iter().map(|(_, p)| p).collect(),
        pinned_found,
        empty,
        dust,
    )
}

/// The `assets.toml` stanza that pins `spec`.
pub fn pin_toml(spec: &PoolSpec) -> String {
    let mut s = format!(
        "[[pool]]\nasset = \"{}\"\ncounter = \"{}\"\nprotocol = \"{}\"\n",
        spec.asset,
        spec.counter.code(),
        spec.protocol.name()
    );
    if spec.kind == PoolKind::Quoted {
        s.push_str("kind = \"quoted\"\n");
    }
    s.push_str(&format!("contract = \"{}\"\n", spec.contract));
    s
}

// ------------------------------------------------------------------ reading

struct Reader<'a> {
    rpc: &'a SorobanRpc,
    decimals: Mutex<HashMap<String, u32>>,
}

impl Reader<'_> {
    fn decimals(&self, token: &str) -> Result<u32, IngestError> {
        if let Some(d) = self
            .decimals
            .lock()
            .ok()
            .and_then(|m| m.get(token).copied())
        {
            return Ok(d);
        }
        let d = soroban::as_u32(&self.rpc.read(token, "decimals", vec![])?)?;
        if let Ok(mut m) = self.decimals.lock() {
            m.insert(token.to_string(), d);
        }
        Ok(d)
    }

    fn read(&self, c: &Candidate) -> Result<ReadPool, IngestError> {
        let pool_type = match c.source {
            Source::Aquarius => {
                soroban::as_symbol(&self.rpc.read(&c.contract, "pool_type", vec![])?)?
            }
            Source::Soroswap => "constant_product".into(),
            Source::Sushi => "concentrated".into(),
            Source::Curve => "curve_stableswap".into(),
        };
        let mut amounts = Vec::with_capacity(c.tokens.len());
        for (i, t) in c.tokens.iter().enumerate() {
            let d = match c.decimals.as_ref().and_then(|d| d.get(i)) {
                Some(&d) => d,
                None => self.decimals(t)?,
            };
            amounts.push(to_fx(held_balance(self.rpc, t, &c.contract)?.raw(), d)?);
        }
        Ok(ReadPool {
            candidate: c.clone(),
            pool_type,
            amounts,
        })
    }
}

/// Lists every pool holding a registered asset and classifies it against the pinned pools.
pub fn discover(
    rpc: &SorobanRpc,
    reg: &Registry,
    xlm_usd: Fx,
    min_usd: Fx,
) -> Result<Discovery, IngestError> {
    let tokens = Tokens::from_registry(reg, rpc.passphrase())?;
    let (sources, candidates) = list_candidates(rpc, &tokens);

    let mut known = HashMap::new();
    for t in tokens.registered.keys().chain([&tokens.usdc, &tokens.xlm]) {
        // Classic SACs carry 7 decimals; contract tokens are asked.
        if !reg
            .assets
            .iter()
            .any(|a| a.contract.as_deref() == Some(t.as_str()))
        {
            known.insert(t.clone(), 7);
        }
    }
    let reader = Reader {
        rpc,
        decimals: Mutex::new(known),
    };
    let reads = par_map(&candidates, WORKERS, |c| reader.read(c));
    let mut ok = Vec::new();
    let mut unreadable = Vec::new();
    for (c, r) in candidates.iter().zip(reads) {
        match r {
            Ok(p) => ok.push(p),
            Err(e) => unreadable.push(format!("{} {}: {e}", c.source.name(), c.contract)),
        }
    }

    // Labels: registered codes, USDC and XLM; other tokens' own symbol, read once.
    let mut labels = HashMap::new();
    let mut unknown = Vec::new();
    for p in &ok {
        for t in &p.candidate.tokens {
            match tokens.known_label(t) {
                Some(l) => {
                    labels.insert(t.clone(), l);
                }
                None if !unknown.contains(t) => unknown.push(t.clone()),
                None => {}
            }
        }
    }
    let symbols = par_map(&unknown, WORKERS, |t| match rpc.read(t, "symbol", vec![]) {
        // Self-reported, so marked: an unregistered token may use any symbol.
        Ok(ScVal::String(s)) => {
            let mut label = s.to_string();
            label.push('?');
            Ok(label)
        }
        _ => Ok(short(t)),
    });
    for (t, s) in unknown.iter().zip(symbols) {
        labels.insert(t.clone(), s.unwrap_or_else(|_| short(t)));
    }

    let all_contracts: HashSet<String> = ok
        .iter()
        .map(|p| p.candidate.contract.clone())
        .chain(candidates.iter().map(|c| c.contract.clone()))
        .collect();
    let pinned_not_found = reg
        .pools
        .iter()
        .filter(|p| !all_contracts.contains(&p.contract))
        .map(|p| format!("{} {} {}", p.asset, p.label(), p.contract))
        .collect();
    let (new_pools, pinned_found, empty, dust) =
        classify(ok, reg, &tokens, &labels, xlm_usd, min_usd);
    Ok(Discovery {
        xlm_usd: xlm_usd.to_string(),
        min_usd: min_usd.to_string(),
        registered_tokens: tokens.registered.len(),
        sources,
        new_pools,
        pinned_found,
        pinned_not_found,
        empty,
        dust,
        unreadable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stellar_xdr::{ScMap, ScMapEntry, ScSymbol};

    const USTRY: &str = "CBLV4ATSIWU67CFSQU2NVRKINQIKUZ2ODSZBUJTJ43VJVRSBTZYOPNUR";
    const USDC: &str = "CCW67TSZV3SSS2HXMBQ5JFGCKJNXKZM7UQUWUZPUTHXSTZLEO7SJMI75";
    const XLM: &str = "CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA";
    const OTHER: &str = "CDIXSYDR7S5OLT56JM7G5Y5LHH6NEFINZOE2YG2TJEXHHYWKLV3FDCCU";
    const POOL_A: &str = "CCX2TYR4AQTPPMTZOIMP3YIBHAYLLSTXVP47PAGTL753PCQFSKV32MIA";
    const POOL_B: &str = "CACX5646BHTJ3CMNDPDTQURAP5REOCUIICJWWQ26DVO3YYYG2UCKKWVY";

    fn addr(c: &str) -> ScVal {
        address_arg(c).unwrap()
    }

    fn vec(items: Vec<ScVal>) -> ScVal {
        ScVal::Vec(Some(items.try_into().unwrap()))
    }

    fn sym(s: &str) -> ScVal {
        ScVal::Symbol(ScSymbol(s.try_into().unwrap()))
    }

    fn map(entries: Vec<(ScVal, ScVal)>) -> ScVal {
        ScVal::Map(Some(ScMap(
            entries
                .into_iter()
                .map(|(key, val)| ScMapEntry { key, val })
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        )))
    }

    fn reg() -> Registry {
        Registry::from_toml(include_str!("../../../assets.toml")).unwrap()
    }

    fn tokens() -> Tokens {
        Tokens::from_registry(&reg(), soroban::MAINNET_PASSPHRASE).unwrap()
    }

    fn fx(s: &str) -> Fx {
        s.parse().unwrap()
    }

    fn read(source: Source, contract: &str, pool_type: &str, t: &[&str], a: &[&str]) -> ReadPool {
        ReadPool {
            candidate: Candidate {
                source,
                contract: contract.into(),
                tokens: t.iter().map(|s| s.to_string()).collect(),
                decimals: None,
            },
            pool_type: pool_type.into(),
            amounts: a.iter().map(|s| fx(s)).collect(),
        }
    }

    #[test]
    fn parses_an_aquarius_page() {
        let hash = ScVal::Bytes(stellar_xdr::ScBytes(vec![0u8; 32].try_into().unwrap()));
        let page = vec(vec![vec(vec![
            vec(vec![addr(USTRY), addr(USDC)]),
            map(vec![(hash, addr(POOL_A))]),
        ])]);
        let sets = parse_aquarius_page(&page).unwrap();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0].0, vec![USTRY.to_string(), USDC.to_string()]);
        assert_eq!(sets[0].1, vec![POOL_A.to_string()]);
        assert!(parse_aquarius_page(&ScVal::U32(1)).is_err());
        assert!(parse_aquarius_page(&vec(vec![vec(vec![addr(USTRY)])])).is_err());
    }

    #[test]
    fn parses_a_curve_registration() {
        let r = map(vec![
            (sym("coin_count"), ScVal::U32(2)),
            (
                sym("coin_decimals"),
                vec(vec![ScVal::U32(7), ScVal::U32(18)]),
            ),
            (sym("coins"), vec(vec![addr(USDC), addr(USTRY)])),
            (sym("pool"), addr(POOL_A)),
        ]);
        let c = parse_curve_registration(&r).unwrap().unwrap();
        assert_eq!(c.contract, POOL_A);
        assert_eq!(c.tokens, vec![USDC.to_string(), USTRY.to_string()]);
        assert_eq!(c.decimals, Some(vec![7, 18]));
        assert_eq!(parse_curve_registration(&ScVal::Void).unwrap(), None);
        let mismatched = map(vec![
            (sym("coin_decimals"), vec(vec![ScVal::U32(7)])),
            (sym("coins"), vec(vec![addr(USDC), addr(USTRY)])),
            (sym("pool"), addr(POOL_A)),
        ]);
        assert!(parse_curve_registration(&mismatched).is_err());
    }

    #[test]
    fn optional_addresses_and_amount_scaling() {
        assert_eq!(optional_contract(&ScVal::Void).unwrap(), None);
        assert_eq!(
            optional_contract(&addr(POOL_A)).unwrap(),
            Some(POOL_A.to_string())
        );
        assert!(optional_contract(&ScVal::U32(1)).is_err());
        assert_eq!(to_fx(10i128.pow(18), 18).unwrap(), Fx::ONE);
        assert_eq!(to_fx(10_000_000, 7).unwrap(), Fx::ONE);
        assert_eq!(to_fx(1_000_000, 6).unwrap(), Fx::ONE);
    }

    #[test]
    fn matches_tokens_by_address_never_by_code() {
        let t = tokens();
        assert_eq!(t.usdc, USDC);
        assert_eq!(t.xlm, XLM);
        assert_eq!(t.registered.get(USTRY).map(String::as_str), Some("USTRY"));
        // Contract-only tokens are matched by their pinned contract.
        assert!(t
            .registered
            .contains_key("CC64WBDGS6QQP22QTTIACYIXT3WF7BBQEYOQPLTP7GTKYY7PZ74QYGSL"));
        assert!(t.holds_registered(&[USDC.into(), USTRY.into()]));
        // A USDC/XLM pool holds no registered asset, and neither does an impostor.
        assert!(!t.holds_registered(&[USDC.into(), XLM.into()]));
        assert!(!t.holds_registered(&[OTHER.into(), USDC.into()]));
    }

    #[test]
    fn suggests_pins_only_for_measurable_pools() {
        let t = tokens();
        let labels = HashMap::from([(OTHER.to_string(), "sUSD".to_string())]);
        let cp = read(
            Source::Aquarius,
            POOL_A,
            "constant_product",
            &[USDC, USTRY],
            &["1", "1"],
        );
        let spec = pin_suggestion(&cp, &t, &labels).unwrap();
        assert_eq!(spec.asset, "USTRY");
        assert_eq!(spec.counter, Counter::Usdc);
        assert_eq!(spec.kind, PoolKind::ConstantProduct);
        spec.validate().unwrap();
        let conc = read(
            Source::Aquarius,
            POOL_A,
            "concentrated",
            &[USTRY, XLM],
            &["1", "1"],
        );
        let spec = pin_suggestion(&conc, &t, &labels).unwrap();
        assert_eq!((spec.counter, spec.kind), (Counter::Xlm, PoolKind::Quoted));
        let sushi = read(
            Source::Sushi,
            POOL_A,
            "concentrated",
            &[USTRY, USDC],
            &["1", "1"],
        );
        assert_eq!(
            pin_suggestion(&sushi, &t, &labels).unwrap().kind,
            PoolKind::Quoted
        );
        pin_suggestion(&sushi, &t, &labels)
            .unwrap()
            .validate()
            .unwrap();
        // Other counters, three-token pools and Curve are not measurable yet.
        let other = read(
            Source::Soroswap,
            POOL_A,
            "constant_product",
            &[USTRY, OTHER],
            &["1", "1"],
        );
        let why = pin_suggestion(&other, &t, &labels).unwrap_err();
        assert!(why.contains("sUSD"), "{why}");
        let three = read(
            Source::Aquarius,
            POOL_A,
            "stable",
            &[USTRY, USDC, XLM],
            &["1", "1", "1"],
        );
        assert!(pin_suggestion(&three, &t, &labels).is_err());
        let curve = read(
            Source::Curve,
            POOL_A,
            "curve_stableswap",
            &[USTRY, USDC],
            &["1", "1"],
        );
        assert!(pin_suggestion(&curve, &t, &labels).is_err());
    }

    #[test]
    fn prices_tokens_from_their_deepest_priced_pool() {
        let t = tokens();
        let xlm_usd = fx("0.25");
        let pools = vec![
            // Deep: 1000 USDC against 1000 USTRY, so USTRY is $1.
            read(
                Source::Aquarius,
                POOL_A,
                "constant_product",
                &[USTRY, USDC],
                &["1000", "1000"],
            ),
            // Shallow: 40 XLM ($10) against 5 USTRY would say $2; ignored, it is shallower.
            read(
                Source::Soroswap,
                POOL_B,
                "constant_product",
                &[XLM, USTRY],
                &["40", "5"],
            ),
            // Concentrated pools do not imply prices from balances.
            read(
                Source::Sushi,
                OTHER,
                "concentrated",
                &[OTHER, USDC],
                &["1", "1000000"],
            ),
            // Paired only with USTRY: priced in the second round, at 100 / 50 = $2.
            read(
                Source::Soroswap,
                "CHOP",
                "constant_product",
                &["CTWO", USTRY],
                &["50", "100"],
            ),
        ];
        let p = implied_prices(&pools, &t, xlm_usd);
        assert_eq!(p.get(USTRY), Some(&Fx::ONE));
        assert_eq!(p.get(XLM), Some(&xlm_usd));
        assert_eq!(p.get(OTHER), None);
        assert_eq!(p.get("CTWO"), Some(&fx("2")));
    }

    #[test]
    fn classifies_pinned_new_dust_and_empty() {
        let r = reg();
        let t = tokens();
        let labels = HashMap::new();
        let pinned = r.pools[0].contract.clone();
        let reads = vec![
            read(
                Source::Aquarius,
                &pinned,
                "constant_product",
                &[USTRY, USDC],
                &["5000", "5000"],
            ),
            read(
                Source::Soroswap,
                "CNEWSMALL",
                "constant_product",
                &[USTRY, USDC],
                &["1500", "1500"],
            ),
            read(
                Source::Soroswap,
                "CNEWBIG",
                "constant_product",
                &[USTRY, USDC],
                &["3000", "3000"],
            ),
            read(
                Source::Soroswap,
                "CDUST",
                "constant_product",
                &[USTRY, XLM],
                &["10", "40"],
            ),
            read(
                Source::Soroswap,
                "CEMPTY",
                "constant_product",
                &[USTRY, XLM],
                &["0", "40"],
            ),
            // Partly priced ($10 of USTRY, the rest unknown) and below the minimum: dust.
            read(
                Source::Aquarius,
                "CPARTLY",
                "concentrated",
                &[USTRY, OTHER],
                &["10", "1"],
            ),
            // Cannot be priced at all: listed, never counted as dust.
            read(
                Source::Aquarius,
                "CUNPRICED",
                "concentrated",
                &[OTHER, "CZZZ"],
                &["5", "5"],
            ),
        ];
        let (new, pinned_found, empty, dust) =
            classify(reads, &r, &t, &labels, fx("0.25"), fx("1000"));
        assert_eq!((pinned_found, empty, dust), (1, 1, 2));
        let ids: Vec<&str> = new.iter().map(|p| p.contract.as_str()).collect();
        // Largest first.
        assert_eq!(ids, vec!["CNEWBIG", "CNEWSMALL", "CUNPRICED"]);
        assert!(new.iter().all(|p| p.status == Status::New));
        let big = &new[0];
        assert_eq!(big.tvl_usd, fx("6000").to_string());
        assert!(big.tvl_complete);
        assert_eq!(big.assets, vec!["USTRY".to_string()]);
        let toml = pin_toml(big.pin.as_ref().unwrap());
        assert!(toml.contains("protocol = \"soroswap\"") && toml.contains("CNEWBIG"));
        assert!(!toml.contains("kind"));
        let unpriced = &new[2];
        assert!(!unpriced.tvl_complete);
        assert!(unpriced.pin.is_none() && unpriced.not_measurable.is_some());
    }

    #[test]
    fn pin_toml_round_trips_through_the_registry() {
        let spec = PoolSpec {
            asset: "USTRY".into(),
            counter: Counter::Xlm,
            protocol: Protocol::Aquarius,
            contract: POOL_B.into(),
            kind: PoolKind::Quoted,
        };
        #[derive(serde::Deserialize)]
        struct One {
            pool: Vec<PoolSpec>,
        }
        let parsed: One = toml::from_str(&pin_toml(&spec)).unwrap();
        assert_eq!(parsed.pool, vec![spec]);
    }

    #[test]
    fn par_map_keeps_order() {
        let items: Vec<u32> = (0..50).collect();
        let out = par_map(&items, 7, |&n| Ok(n * 2));
        let got: Vec<u32> = out.into_iter().map(Result::unwrap).collect();
        assert_eq!(got, items.iter().map(|n| n * 2).collect::<Vec<_>>());
        assert!(par_map(&Vec::<u32>::new(), 4, |&n| Ok(n)).is_empty());
    }

    #[test]
    fn shortens_addresses() {
        assert_eq!(short(USDC), "CCW67..MI75");
        assert_eq!(short("abc"), "abc");
    }
}
