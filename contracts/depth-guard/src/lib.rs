//! # Orbit depth guard
//!
//! A SEP-40 price oracle that a Blend v2 pool (or any SEP-40 consumer) can be created with,
//! unchanged. It forwards every read to an underlying price oracle, except that a price is
//! only returned for an asset while Orbit's depth oracle holds a fresh figure for it that is
//! at least the asset's configured minimum. Otherwise `lastprice`, `price` and `prices`
//! return `None`: **no depth, no price.**
//!
//! ## What `None` does to a Blend v2 pool
//! Blend's `load_price` unwraps `lastprice` and panics when it is `None`. Every action that
//! values a position holding the asset therefore fails: new borrows and collateral
//! withdrawals by users who hold it, **and liquidations of those users**. Supplying more
//! collateral and repaying keep working, because they do not value positions.
//!
//! So `Guard` mode is safe for keeping new exposure out of an asset that has no exit, and
//! dangerous for an asset the pool already lends against: a drop in depth freezes the
//! positions that are most in need of liquidation. Each asset therefore has a mode:
//!
//! - [`Mode::Guard`]: fail closed as above.
//! - [`Mode::Pass`]: forward the price whatever the depth. For debt assets (USDC) and the
//!   admin's lever to unfreeze liquidations in a pool that already holds the asset.
//!
//! An asset with no configuration gets no price at all, so forgetting to list an asset fails
//! closed rather than open. See `docs-site/contract/depth-guard.mdx` for the full tradeoff.
//!
//! ## Trust
//! The admin chooses the underlying price oracle, so the admin is the pool's price authority.
//! Use a multisig. The admin role moves only with the signatures of both the current and the
//! new admin.

#![no_std]

use soroban_sdk::{
    contract, contractclient, contracterror, contractevent, contractimpl, contracttype,
    panic_with_error, Address, Env, Map, Symbol, Vec,
};

/// Most assets that can carry a configuration. Configurations live in instance storage,
/// which is loaded on every call, so the list must stay small.
pub const MAX_ASSETS: u32 = 32;
/// Longest accepted `max_age_secs`. Blend itself rejects prices older than a day; a depth
/// figure older than that says nothing about today's market.
pub const MAX_AGE_LIMIT_SECS: u64 = 24 * 3600;
/// Largest accepted `min_exit_usd`, the same sanity cap as the depth oracle ($1T, 7 decimals).
pub const MAX_EXIT_USD: i128 = 1_000_000_000_000 * 10_000_000;

const DAY_LEDGERS: u32 = 17_280; // ~5s ledgers
const TTL_THRESHOLD: u32 = 7 * DAY_LEDGERS;
const TTL_EXTEND_TO: u32 = 30 * DAY_LEDGERS;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    BadBand = 1,
    BadMaxAge = 2,
    BadMinimum = 3,
    BadAddress = 4,
    TooManyAssets = 5,
    NotInitialized = 6,
    NotConfigured = 7,
}

/// SEP-40 asset identifier (same encoding as the depth oracle's `Asset`).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Asset {
    Stellar(Address),
    Other(Symbol),
}

/// SEP-40 price record.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceData {
    pub price: i128,
    pub timestamp: u64,
}

/// Same encoding as the depth oracle's `DepthRecord`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DepthRecord {
    pub exit_usd: i128,
    pub timestamp: u64,
    pub samples: u32,
}

/// The SEP-40 price feed interface, exactly as Blend v2 calls it (`sep-40-oracle` 1.2).
#[allow(dead_code)]
#[contractclient(name = "PriceFeedClient")]
pub trait PriceFeed {
    fn base(env: Env) -> Asset;
    fn assets(env: Env) -> Vec<Asset>;
    fn decimals(env: Env) -> u32;
    fn resolution(env: Env) -> u32;
    fn price(env: Env, asset: Asset, timestamp: u64) -> Option<PriceData>;
    fn prices(env: Env, asset: Asset, records: u32) -> Option<Vec<PriceData>>;
    fn lastprice(env: Env, asset: Asset) -> Option<PriceData>;
}

/// The part of the Orbit depth oracle the guard reads.
#[allow(dead_code)]
#[contractclient(name = "DepthOracleClient")]
pub trait DepthOracle {
    fn depth(env: Env, asset: Asset, band_bps: u32) -> Option<DepthRecord>;
}

#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Mode {
    /// Return no price unless depth is fresh and at least `min_exit_usd`.
    Guard,
    /// Forward the price whatever the depth.
    Pass,
}

/// Per-asset configuration.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetGuard {
    pub mode: Mode,
    /// Key of the asset in the depth oracle. Usually the same as the price key; differs when
    /// the depth oracle is keyed by mainnet addresses (as Orbit's testnet oracle is).
    pub depth_asset: Asset,
    /// Least USD (7 decimals) that must be sellable within the band. To keep a pool's
    /// collateral in the asset under X% of the exit, set it to collateral / X.
    pub min_exit_usd: i128,
}

/// Settings shared by every asset.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Params {
    /// Slippage band the depth is read at, in bps (1..=9999).
    pub band_bps: u32,
    /// Oldest depth figure accepted, in seconds (1..=86400).
    pub max_age_secs: u64,
    /// Fewest snapshots the depth figure must have been taken over.
    pub min_samples: u32,
}

/// Why a price is, or is not, being returned for an asset.
#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Status {
    /// `Pass` mode: forwarded without a depth check.
    Pass,
    /// `Guard` mode and the depth check passes.
    Healthy,
    /// The asset has no configuration.
    NotConfigured,
    /// The depth oracle has no figure for the asset at the band.
    NoDepth,
    /// The newest figure is older than `max_age_secs`.
    Stale,
    /// The newest figure was taken over fewer than `min_samples` snapshots.
    TooFewSamples,
    /// The newest figure is below `min_exit_usd`.
    BelowMinimum,
}

#[contracttype]
#[derive(Clone)]
enum Key {
    Admin,
    Underlying,
    DepthOracle,
    Params,
    Guards,
}

#[contractevent(topics = ["admin"])]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminChanged {
    pub admin: Address,
}

#[contractevent(topics = ["underlying"])]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnderlyingChanged {
    pub oracle: Address,
}

#[contractevent(topics = ["depth_oracle"])]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DepthOracleChanged {
    pub oracle: Address,
}

#[contractevent(topics = ["params"])]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParamsChanged {
    pub params: Params,
}

#[contractevent(topics = ["asset_set"])]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetSet {
    #[topic]
    pub asset: Asset,
    pub guard: AssetGuard,
}

#[contractevent(topics = ["asset_removed"])]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetRemoved {
    #[topic]
    pub asset: Asset,
}

#[contract]
pub struct DepthGuard;

#[contractimpl]
impl DepthGuard {
    pub fn __constructor(
        env: Env,
        admin: Address,
        underlying: Address,
        depth_oracle: Address,
        params: Params,
    ) {
        validate_params(&env, &params);
        validate_oracles(&env, &underlying, &depth_oracle);
        let s = env.storage().instance();
        s.set(&Key::Admin, &admin);
        s.set(&Key::Underlying, &underlying);
        s.set(&Key::DepthOracle, &depth_oracle);
        s.set(&Key::Params, &params);
        s.set(&Key::Guards, &Map::<Asset, AssetGuard>::new(&env));
        bump_instance(&env);
    }

    // ---------------------------------------------------------------- admin

    /// Hands the admin role to `new_admin`. Needs both the current and the new admin's
    /// signatures, so the role cannot be sent to a mistyped or unowned address.
    pub fn set_admin(env: Env, new_admin: Address) {
        read_admin(&env).require_auth();
        new_admin.require_auth();
        env.storage().instance().set(&Key::Admin, &new_admin);
        bump_instance(&env);
        AdminChanged { admin: new_admin }.publish(&env);
    }

    /// Points the guard at another SEP-40 price oracle. Admin only.
    pub fn set_underlying(env: Env, oracle: Address) {
        read_admin(&env).require_auth();
        validate_oracles(&env, &oracle, &read_addr(&env, Key::DepthOracle));
        env.storage().instance().set(&Key::Underlying, &oracle);
        bump_instance(&env);
        UnderlyingChanged { oracle }.publish(&env);
    }

    /// Points the guard at another depth oracle. Admin only.
    pub fn set_depth_oracle(env: Env, oracle: Address) {
        read_admin(&env).require_auth();
        validate_oracles(&env, &read_addr(&env, Key::Underlying), &oracle);
        env.storage().instance().set(&Key::DepthOracle, &oracle);
        bump_instance(&env);
        DepthOracleChanged { oracle }.publish(&env);
    }

    /// Changes band, maximum age and minimum samples. Admin only.
    pub fn set_params(env: Env, params: Params) {
        read_admin(&env).require_auth();
        validate_params(&env, &params);
        env.storage().instance().set(&Key::Params, &params);
        bump_instance(&env);
        ParamsChanged { params }.publish(&env);
    }

    /// Adds or replaces the configuration of `asset`. Admin only.
    pub fn set_asset(env: Env, asset: Asset, guard: AssetGuard) {
        read_admin(&env).require_auth();
        if guard.min_exit_usd < 0 || guard.min_exit_usd > MAX_EXIT_USD {
            panic_with_error!(&env, Error::BadMinimum);
        }
        let mut guards = read_guards(&env);
        if !guards.contains_key(asset.clone()) && guards.len() >= MAX_ASSETS {
            panic_with_error!(&env, Error::TooManyAssets);
        }
        guards.set(asset.clone(), guard.clone());
        env.storage().instance().set(&Key::Guards, &guards);
        bump_instance(&env);
        AssetSet { asset, guard }.publish(&env);
    }

    /// Removes the configuration of `asset`, after which it gets no price. Admin only.
    pub fn remove_asset(env: Env, asset: Asset) {
        read_admin(&env).require_auth();
        let mut guards = read_guards(&env);
        if !guards.contains_key(asset.clone()) {
            panic_with_error!(&env, Error::NotConfigured);
        }
        guards.remove(asset.clone());
        env.storage().instance().set(&Key::Guards, &guards);
        bump_instance(&env);
        AssetRemoved { asset }.publish(&env);
    }

    pub fn admin(env: Env) -> Address {
        read_admin(&env)
    }

    pub fn underlying(env: Env) -> Address {
        read_addr(&env, Key::Underlying)
    }

    pub fn depth_oracle(env: Env) -> Address {
        read_addr(&env, Key::DepthOracle)
    }

    pub fn params(env: Env) -> Params {
        read_params(&env)
    }

    pub fn asset_guard(env: Env, asset: Asset) -> Option<AssetGuard> {
        read_guards(&env).get(asset)
    }

    /// Whether a price is being returned for `asset` right now, and if not, why.
    pub fn status(env: Env, asset: Asset) -> Status {
        check(&env, &asset)
    }

    // ---------------------------------------------------------------- SEP-40

    pub fn base(env: Env) -> Asset {
        underlying(&env).base()
    }

    pub fn assets(env: Env) -> Vec<Asset> {
        underlying(&env).assets()
    }

    pub fn decimals(env: Env) -> u32 {
        underlying(&env).decimals()
    }

    pub fn resolution(env: Env) -> u32 {
        underlying(&env).resolution()
    }

    /// The underlying price at `timestamp`, if the asset passes the depth check now.
    pub fn price(env: Env, asset: Asset, timestamp: u64) -> Option<PriceData> {
        if !passes(&env, &asset) {
            return None;
        }
        underlying(&env).price(&asset, &timestamp)
    }

    /// The underlying price history, if the asset passes the depth check now.
    pub fn prices(env: Env, asset: Asset, records: u32) -> Option<Vec<PriceData>> {
        if !passes(&env, &asset) {
            return None;
        }
        underlying(&env).prices(&asset, &records)
    }

    /// The underlying latest price, if the asset passes the depth check now.
    pub fn lastprice(env: Env, asset: Asset) -> Option<PriceData> {
        if !passes(&env, &asset) {
            return None;
        }
        underlying(&env).lastprice(&asset)
    }
}

fn passes(env: &Env, asset: &Asset) -> bool {
    // Every price read renews the contract's own storage, so a pool that keeps reading prices
    // keeps the guard alive without anyone calling it separately.
    bump_instance(env);
    matches!(check(env, asset), Status::Pass | Status::Healthy)
}

fn check(env: &Env, asset: &Asset) -> Status {
    let Some(guard) = read_guards(env).get(asset.clone()) else {
        return Status::NotConfigured;
    };
    if guard.mode == Mode::Pass {
        return Status::Pass;
    }
    let params = read_params(env);
    let depth = DepthOracleClient::new(env, &read_addr(env, Key::DepthOracle));
    let Some(rec) = depth.depth(&guard.depth_asset, &params.band_bps) else {
        return Status::NoDepth;
    };
    let now = env.ledger().timestamp();
    if now.saturating_sub(rec.timestamp) > params.max_age_secs {
        return Status::Stale;
    }
    if rec.samples < params.min_samples {
        return Status::TooFewSamples;
    }
    if rec.exit_usd < guard.min_exit_usd {
        return Status::BelowMinimum;
    }
    Status::Healthy
}

fn validate_params(env: &Env, p: &Params) {
    if p.band_bps == 0 || p.band_bps >= 10_000 {
        panic_with_error!(env, Error::BadBand);
    }
    if p.max_age_secs == 0 || p.max_age_secs > MAX_AGE_LIMIT_SECS {
        panic_with_error!(env, Error::BadMaxAge);
    }
}

fn validate_oracles(env: &Env, underlying: &Address, depth_oracle: &Address) {
    let me = env.current_contract_address();
    if *underlying == me || *depth_oracle == me || underlying == depth_oracle {
        panic_with_error!(env, Error::BadAddress);
    }
}

fn underlying(env: &Env) -> PriceFeedClient<'_> {
    PriceFeedClient::new(env, &read_addr(env, Key::Underlying))
}

fn read_admin(env: &Env) -> Address {
    read_addr(env, Key::Admin)
}

fn read_addr(env: &Env, key: Key) -> Address {
    match env.storage().instance().get(&key) {
        Some(a) => a,
        None => panic_with_error!(env, Error::NotInitialized),
    }
}

fn read_params(env: &Env) -> Params {
    match env.storage().instance().get(&Key::Params) {
        Some(p) => p,
        None => panic_with_error!(env, Error::NotInitialized),
    }
}

fn read_guards(env: &Env) -> Map<Asset, AssetGuard> {
    env.storage()
        .instance()
        .get(&Key::Guards)
        .unwrap_or(Map::new(env))
}

fn bump_instance(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
}

#[cfg(test)]
mod test;
