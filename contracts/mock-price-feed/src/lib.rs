//! # Mock SEP-40 price feed (local demo only)
//!
//! Anyone can set any price. It exists so `scripts/depth-guard-demo.sh` has an underlying
//! price oracle to wrap on a local network. **Never deploy it anywhere else.**

#![no_std]

use soroban_sdk::{contract, contractimpl, contracttype, Env, Map, Symbol, Vec};

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Asset {
    Stellar(soroban_sdk::Address),
    Other(Symbol),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceData {
    pub price: i128,
    pub timestamp: u64,
}

#[contracttype]
#[derive(Clone)]
enum Key {
    Prices,
}

#[contract]
pub struct MockPriceFeed;

#[contractimpl]
impl MockPriceFeed {
    /// Sets the price of `asset` (14 decimals), stamped with the current ledger time.
    pub fn set_price(env: Env, asset: Asset, price: i128) {
        let mut m = prices(&env);
        m.set(
            asset,
            PriceData {
                price,
                timestamp: env.ledger().timestamp(),
            },
        );
        env.storage().instance().set(&Key::Prices, &m);
    }

    pub fn base(env: Env) -> Asset {
        Asset::Other(Symbol::new(&env, "USD"))
    }

    pub fn assets(env: Env) -> Vec<Asset> {
        prices(&env).keys()
    }

    pub fn decimals(_env: Env) -> u32 {
        14
    }

    pub fn resolution(_env: Env) -> u32 {
        300
    }

    pub fn price(env: Env, asset: Asset, _timestamp: u64) -> Option<PriceData> {
        prices(&env).get(asset)
    }

    pub fn prices(env: Env, asset: Asset, _records: u32) -> Option<Vec<PriceData>> {
        let p = prices(&env).get(asset)?;
        Some(Vec::from_array(&env, [p]))
    }

    pub fn lastprice(env: Env, asset: Asset) -> Option<PriceData> {
        prices(&env).get(asset)
    }
}

fn prices(env: &Env) -> Map<Asset, PriceData> {
    env.storage()
        .instance()
        .get(&Key::Prices)
        .unwrap_or(Map::new(env))
}
