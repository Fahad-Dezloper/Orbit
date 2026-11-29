#![cfg(test)]
extern crate std;

use soroban_sdk::testutils::{Address as _, Ledger, MockAuth, MockAuthInvoke};
use soroban_sdk::{contract, contractimpl, contracttype, vec, Address, Env, IntoVal, Symbol, Vec};

use orbit_depth_oracle::{
    Asset as DepthAsset, DepthOracle as RealDepthOracle,
    DepthOracleClient as RealDepthOracleClient, DepthUpdate,
};

use crate::{
    Asset, AssetGuard, DepthGuard, DepthGuardClient, Error, Mode, Params, PriceData,
    PriceFeedClient, Status, MAX_AGE_LIMIT_SECS, MAX_ASSETS,
};

const NOW: u64 = 1_800_000_000;
const TEN_PCT: u32 = 1_000;
const HOUR: u64 = 3600;

fn usd(n: i128) -> i128 {
    n * 10_000_000
}

// ------------------------------------------------------- mock SEP-40 price oracle

#[contracttype]
enum MockKey {
    Price(Asset),
}

/// A minimal SEP-40 feed: one settable price per asset, 14 decimals like Reflector.
#[contract]
pub struct MockPriceOracle;

#[contractimpl]
impl MockPriceOracle {
    pub fn set(env: Env, asset: Asset, price: i128, timestamp: u64) {
        env.storage()
            .instance()
            .set(&MockKey::Price(asset), &PriceData { price, timestamp });
    }
    pub fn base(env: Env) -> Asset {
        Asset::Other(Symbol::new(&env, "USD"))
    }
    pub fn assets(env: Env) -> Vec<Asset> {
        vec![&env, Asset::Other(Symbol::new(&env, "USTRY"))]
    }
    pub fn decimals(_env: Env) -> u32 {
        14
    }
    pub fn resolution(_env: Env) -> u32 {
        300
    }
    pub fn price(env: Env, asset: Asset, _timestamp: u64) -> Option<PriceData> {
        Self::lastprice(env, asset)
    }
    pub fn prices(env: Env, asset: Asset, _records: u32) -> Option<Vec<PriceData>> {
        let p = Self::lastprice(env.clone(), asset)?;
        Some(vec![&env, p])
    }
    pub fn lastprice(env: Env, asset: Asset) -> Option<PriceData> {
        env.storage().instance().get(&MockKey::Price(asset))
    }
}

// ------------------------------------------ a consumer that reads prices like Blend v2

/// Reproduces Blend v2's `Pool::load_price`: unwrap `lastprice`, reject prices over a day
/// old or not positive. Panics exactly where a Blend action would.
#[contract]
pub struct BlendLikePool;

#[contractimpl]
impl BlendLikePool {
    pub fn load_price(env: Env, oracle: Address, asset: Address) -> i128 {
        let client = PriceFeedClient::new(&env, &oracle);
        let p = client.lastprice(&Asset::Stellar(asset)).unwrap();
        if p.timestamp + 24 * 60 * 60 < env.ledger().timestamp() || p.price <= 0 {
            panic!("InvalidPrice");
        }
        p.price
    }
}

// ------------------------------------------------------------------------- setup

struct Setup {
    env: Env,
    guard: DepthGuardClient<'static>,
    prices: MockPriceOracleClient<'static>,
    depth: RealDepthOracleClient<'static>,
    admin: Address,
    token: Address,
    asset: Asset,
}

fn params() -> Params {
    Params {
        band_bps: TEN_PCT,
        max_age_secs: 2 * HOUR,
        min_samples: 12,
    }
}

fn setup() -> Setup {
    let env = Env::default();
    env.ledger().with_mut(|l| l.timestamp = NOW);
    let admin = Address::generate(&env);
    let publisher = Address::generate(&env);
    let prices_id = env.register(MockPriceOracle, ());
    let depth_id = env.register(RealDepthOracle, (&admin, &publisher));
    let guard_id = env.register(
        DepthGuard,
        (admin.clone(), prices_id.clone(), depth_id.clone(), params()),
    );
    let token = Address::generate(&env);
    let asset = Asset::Stellar(token.clone());
    let s = Setup {
        guard: DepthGuardClient::new(&env, &guard_id),
        prices: MockPriceOracleClient::new(&env, &prices_id),
        depth: RealDepthOracleClient::new(&env, &depth_id),
        env,
        admin,
        token,
        asset,
    };
    s.prices.set(&s.asset, &100_000_000_000_000, &(NOW - 60));
    s
}

fn guard_cfg(s: &Setup, min_exit: i128) -> AssetGuard {
    AssetGuard {
        mode: Mode::Guard,
        depth_asset: s.asset.clone(),
        min_exit_usd: min_exit,
    }
}

fn publish(s: &Setup, asset: &Asset, exit_usd: i128, ts: u64, samples: u32) {
    let a = match asset {
        Asset::Stellar(x) => DepthAsset::Stellar(x.clone()),
        Asset::Other(x) => DepthAsset::Other(x.clone()),
    };
    s.env.mock_all_auths();
    s.depth.publish(&vec![
        &s.env,
        DepthUpdate {
            asset: a,
            band_bps: TEN_PCT,
            exit_usd,
            timestamp: ts,
            samples,
        },
    ]);
}

fn guarded(min_exit: i128) -> Setup {
    let s = setup();
    s.env.mock_all_auths();
    s.guard.set_asset(&s.asset, &guard_cfg(&s, min_exit));
    s
}

fn price() -> Option<PriceData> {
    Some(PriceData {
        price: 100_000_000_000_000,
        timestamp: NOW - 60,
    })
}

// ------------------------------------------------------------------- passthrough

#[test]
fn passes_price_through_when_depth_is_fine() {
    let s = guarded(usd(100_000));
    publish(&s, &s.asset, usd(271_086), NOW - 30, 24);
    assert_eq!(s.guard.status(&s.asset), Status::Healthy);
    assert_eq!(s.guard.lastprice(&s.asset), price());
    assert_eq!(s.guard.price(&s.asset, &(NOW - 60)), price());
    assert_eq!(
        s.guard.prices(&s.asset, &5),
        Some(vec![&s.env, price().unwrap()])
    );
}

#[test]
fn depth_exactly_at_minimum_passes() {
    let s = guarded(usd(100_000));
    publish(&s, &s.asset, usd(100_000), NOW - 30, 12);
    assert_eq!(s.guard.status(&s.asset), Status::Healthy);
    assert_eq!(s.guard.lastprice(&s.asset), price());
}

#[test]
fn metadata_is_forwarded() {
    let s = setup();
    assert_eq!(s.guard.decimals(), 14);
    assert_eq!(s.guard.resolution(), 300);
    assert_eq!(s.guard.base(), Asset::Other(Symbol::new(&s.env, "USD")));
    assert_eq!(
        s.guard.assets(),
        vec![&s.env, Asset::Other(Symbol::new(&s.env, "USTRY"))]
    );
}

#[test]
fn missing_underlying_price_stays_missing() {
    let s = guarded(0);
    let other = Asset::Stellar(Address::generate(&s.env));
    s.env.mock_all_auths();
    s.guard.set_asset(
        &other,
        &AssetGuard {
            mode: Mode::Pass,
            depth_asset: other.clone(),
            min_exit_usd: 0,
        },
    );
    assert_eq!(s.guard.lastprice(&other), None);
}

#[test]
fn pass_mode_ignores_depth() {
    let s = setup();
    s.env.mock_all_auths();
    let mut cfg = guard_cfg(&s, usd(1_000_000));
    cfg.mode = Mode::Pass;
    s.guard.set_asset(&s.asset, &cfg);
    // No depth published at all.
    assert_eq!(s.guard.status(&s.asset), Status::Pass);
    assert_eq!(s.guard.lastprice(&s.asset), price());
}

#[test]
fn depth_can_be_read_under_a_different_key() {
    // Orbit's testnet oracle is keyed by mainnet SAC addresses.
    let s = setup();
    let mainnet_key = Asset::Stellar(Address::generate(&s.env));
    s.env.mock_all_auths();
    s.guard.set_asset(
        &s.asset,
        &AssetGuard {
            mode: Mode::Guard,
            depth_asset: mainnet_key.clone(),
            min_exit_usd: usd(10),
        },
    );
    publish(&s, &mainnet_key, usd(50), NOW - 30, 24);
    assert_eq!(s.guard.lastprice(&s.asset), price());
}

// ------------------------------------------------------------------- fail closed

#[test]
fn no_price_for_unconfigured_asset() {
    let s = setup();
    publish(&s, &s.asset, usd(271_086), NOW - 30, 24);
    assert_eq!(s.guard.status(&s.asset), Status::NotConfigured);
    assert_eq!(s.guard.lastprice(&s.asset), None);
}

#[test]
fn no_price_when_depth_is_missing() {
    let s = guarded(usd(1));
    assert_eq!(s.guard.status(&s.asset), Status::NoDepth);
    assert_eq!(s.guard.lastprice(&s.asset), None);
    assert_eq!(s.guard.price(&s.asset, &NOW), None);
    assert_eq!(s.guard.prices(&s.asset, &5), None);
}

#[test]
fn no_price_when_depth_is_only_at_another_band() {
    let s = guarded(usd(1));
    s.env.mock_all_auths();
    let a = DepthAsset::Stellar(s.token.clone());
    s.depth.publish(&vec![
        &s.env,
        DepthUpdate {
            asset: a,
            band_bps: 200,
            exit_usd: usd(1_000_000),
            timestamp: NOW - 30,
            samples: 24,
        },
    ]);
    assert_eq!(s.guard.status(&s.asset), Status::NoDepth);
    assert_eq!(s.guard.lastprice(&s.asset), None);
}

#[test]
fn no_price_when_depth_is_stale() {
    let s = guarded(usd(100_000));
    publish(&s, &s.asset, usd(271_086), NOW - 30, 24);
    assert!(s.guard.lastprice(&s.asset).is_some());
    // Publisher stops; two hours and a bit later the figure is too old.
    s.env
        .ledger()
        .with_mut(|l| l.timestamp = NOW - 30 + 2 * HOUR + 1);
    s.prices.set(&s.asset, &100_000_000_000_000, &(NOW + HOUR));
    assert_eq!(s.guard.status(&s.asset), Status::Stale);
    assert_eq!(s.guard.lastprice(&s.asset), None);
}

#[test]
fn no_price_when_too_few_samples() {
    let s = guarded(usd(100_000));
    publish(&s, &s.asset, usd(271_086), NOW - 30, 11);
    assert_eq!(s.guard.status(&s.asset), Status::TooFewSamples);
    assert_eq!(s.guard.lastprice(&s.asset), None);
}

#[test]
fn no_price_when_depth_is_below_minimum() {
    let s = guarded(usd(100_000));
    publish(&s, &s.asset, usd(99_999), NOW - 30, 24);
    assert_eq!(s.guard.status(&s.asset), Status::BelowMinimum);
    assert_eq!(s.guard.lastprice(&s.asset), None);
    assert_eq!(s.guard.price(&s.asset, &NOW), None);
    assert_eq!(s.guard.prices(&s.asset, &1), None);
}

#[test]
fn no_price_when_depth_falls_after_being_fine() {
    let s = guarded(usd(100_000));
    publish(&s, &s.asset, usd(271_086), NOW - 600, 24);
    assert!(s.guard.lastprice(&s.asset).is_some());
    publish(&s, &s.asset, usd(0), NOW - 30, 24);
    assert_eq!(s.guard.lastprice(&s.asset), None);
}

#[test]
fn removed_asset_gets_no_price() {
    let s = guarded(0);
    publish(&s, &s.asset, usd(1), NOW - 30, 24);
    assert!(s.guard.lastprice(&s.asset).is_some());
    s.env.mock_all_auths();
    s.guard.remove_asset(&s.asset);
    assert_eq!(s.guard.asset_guard(&s.asset), None);
    assert_eq!(s.guard.lastprice(&s.asset), None);
    assert_eq!(
        s.guard.try_remove_asset(&s.asset),
        Err(Ok(Error::NotConfigured.into()))
    );
}

#[test]
fn blend_style_consumer_fails_on_missing_depth_and_works_on_healthy_depth() {
    let s = guarded(usd(100_000));
    let pool = BlendLikePoolClient::new(&s.env, &s.env.register(BlendLikePool, ()));
    assert!(pool.try_load_price(&s.guard.address, &s.token).is_err());
    publish(&s, &s.asset, usd(271_086), NOW - 30, 24);
    assert_eq!(
        pool.load_price(&s.guard.address, &s.token),
        100_000_000_000_000
    );
    // Switching to Pass is the lever that restores prices (and liquidations) at once.
    publish(&s, &s.asset, usd(0), NOW - 20, 24);
    assert!(pool.try_load_price(&s.guard.address, &s.token).is_err());
    s.env.mock_all_auths();
    let mut cfg = guard_cfg(&s, usd(100_000));
    cfg.mode = Mode::Pass;
    s.guard.set_asset(&s.asset, &cfg);
    assert_eq!(
        pool.load_price(&s.guard.address, &s.token),
        100_000_000_000_000
    );
}

// --------------------------------------------------------------------- admin auth

#[test]
fn admin_setters_need_the_admin_signature() {
    let s = setup();
    let stranger = Address::generate(&s.env);
    let cfg = guard_cfg(&s, 0);
    let new_oracle = Address::generate(&s.env);

    let invoke_asset = MockAuthInvoke {
        contract: &s.guard.address,
        fn_name: "set_asset",
        args: (s.asset.clone(), cfg.clone()).into_val(&s.env),
        sub_invokes: &[],
    };
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &invoke_asset,
        }])
        .try_set_asset(&s.asset, &cfg);
    assert!(res.is_err(), "a stranger cannot configure assets");

    let invoke_under = MockAuthInvoke {
        contract: &s.guard.address,
        fn_name: "set_underlying",
        args: (new_oracle.clone(),).into_val(&s.env),
        sub_invokes: &[],
    };
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &invoke_under,
        }])
        .try_set_underlying(&new_oracle);
    assert!(res.is_err(), "a stranger cannot swap the price oracle");

    let invoke_depth = MockAuthInvoke {
        contract: &s.guard.address,
        fn_name: "set_depth_oracle",
        args: (new_oracle.clone(),).into_val(&s.env),
        sub_invokes: &[],
    };
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &invoke_depth,
        }])
        .try_set_depth_oracle(&new_oracle);
    assert!(res.is_err(), "a stranger cannot swap the depth oracle");

    let mut p = params();
    p.min_samples = 0;
    let invoke_params = MockAuthInvoke {
        contract: &s.guard.address,
        fn_name: "set_params",
        args: (p.clone(),).into_val(&s.env),
        sub_invokes: &[],
    };
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &invoke_params,
        }])
        .try_set_params(&p);
    assert!(res.is_err(), "a stranger cannot change params");

    let invoke_remove = MockAuthInvoke {
        contract: &s.guard.address,
        fn_name: "remove_asset",
        args: (s.asset.clone(),).into_val(&s.env),
        sub_invokes: &[],
    };
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &stranger,
            invoke: &invoke_remove,
        }])
        .try_remove_asset(&s.asset);
    assert!(res.is_err(), "a stranger cannot remove assets");

    // The admin can do all of it.
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &s.admin,
            invoke: &invoke_asset,
        }])
        .try_set_asset(&s.asset, &cfg);
    assert!(res.is_ok());
    assert_eq!(s.guard.asset_guard(&s.asset), Some(cfg));
    s.guard
        .mock_auths(&[MockAuth {
            address: &s.admin,
            invoke: &invoke_params,
        }])
        .set_params(&p);
    assert_eq!(s.guard.params(), p);
    s.guard
        .mock_auths(&[MockAuth {
            address: &s.admin,
            invoke: &invoke_under,
        }])
        .set_underlying(&new_oracle);
    assert_eq!(s.guard.underlying(), new_oracle);
}

#[test]
fn set_depth_oracle_by_admin() {
    let s = setup();
    let next = Address::generate(&s.env);
    s.env.mock_all_auths();
    s.guard.set_depth_oracle(&next);
    assert_eq!(s.guard.depth_oracle(), next);
}

#[test]
fn admin_moves_only_with_both_signatures() {
    let s = setup();
    let next = Address::generate(&s.env);
    let invoke = MockAuthInvoke {
        contract: &s.guard.address,
        fn_name: "set_admin",
        args: (next.clone(),).into_val(&s.env),
        sub_invokes: &[],
    };
    // Only the current admin signs: refused.
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &s.admin,
            invoke: &invoke,
        }])
        .try_set_admin(&next);
    assert!(res.is_err(), "the new admin must also sign");
    // Only the new admin signs: refused.
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &next,
            invoke: &invoke,
        }])
        .try_set_admin(&next);
    assert!(res.is_err(), "the current admin must also sign");
    // Both sign.
    s.guard
        .mock_auths(&[
            MockAuth {
                address: &s.admin,
                invoke: &invoke,
            },
            MockAuth {
                address: &next,
                invoke: &invoke,
            },
        ])
        .set_admin(&next);
    assert_eq!(s.guard.admin(), next);
    // The old admin has lost the role.
    let cfg = guard_cfg(&s, 0);
    let res = s
        .guard
        .mock_auths(&[MockAuth {
            address: &s.admin,
            invoke: &MockAuthInvoke {
                contract: &s.guard.address,
                fn_name: "set_asset",
                args: (s.asset.clone(), cfg.clone()).into_val(&s.env),
                sub_invokes: &[],
            },
        }])
        .try_set_asset(&s.asset, &cfg);
    assert!(res.is_err());
}

#[test]
fn reads_need_no_signature() {
    let s = guarded(0);
    publish(&s, &s.asset, usd(1), NOW - 30, 24);
    let env = &s.env;
    // A fresh client with no auth mocking at all.
    let client = DepthGuardClient::new(env, &s.guard.address);
    env.set_auths(&[]);
    assert!(client.lastprice(&s.asset).is_some());
    assert_eq!(client.status(&s.asset), Status::Healthy);
}

// --------------------------------------------------------------------- bad config

fn try_construct(s: &Setup, underlying: &Address, depth: &Address, p: Params) -> bool {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        s.env.register(
            DepthGuard,
            (s.admin.clone(), underlying.clone(), depth.clone(), p),
        )
    }));
    res.is_ok()
}

#[test]
fn constructor_rejects_bad_config() {
    let s = setup();
    let u = s.prices.address.clone();
    let d = s.depth.address.clone();
    assert!(try_construct(&s, &u, &d, params()));
    let mut p = params();
    p.band_bps = 0;
    assert!(!try_construct(&s, &u, &d, p));
    let mut p = params();
    p.band_bps = 10_000;
    assert!(!try_construct(&s, &u, &d, p));
    let mut p = params();
    p.max_age_secs = 0;
    assert!(!try_construct(&s, &u, &d, p));
    let mut p = params();
    p.max_age_secs = MAX_AGE_LIMIT_SECS + 1;
    assert!(!try_construct(&s, &u, &d, p));
    assert!(!try_construct(&s, &u, &u, params()), "same oracle twice");
}

#[test]
fn setters_reject_bad_config() {
    let s = setup();
    s.env.mock_all_auths();
    let mut p = params();
    p.band_bps = 0;
    assert_eq!(s.guard.try_set_params(&p), Err(Ok(Error::BadBand.into())));
    p.band_bps = 10_000;
    assert_eq!(s.guard.try_set_params(&p), Err(Ok(Error::BadBand.into())));
    let mut p = params();
    p.max_age_secs = 0;
    assert_eq!(s.guard.try_set_params(&p), Err(Ok(Error::BadMaxAge.into())));
    p.max_age_secs = MAX_AGE_LIMIT_SECS + 1;
    assert_eq!(s.guard.try_set_params(&p), Err(Ok(Error::BadMaxAge.into())));
    assert_eq!(s.guard.params(), params(), "rejected params are not stored");

    let me = s.guard.address.clone();
    assert_eq!(
        s.guard.try_set_underlying(&me),
        Err(Ok(Error::BadAddress.into()))
    );
    assert_eq!(
        s.guard.try_set_underlying(&s.depth.address),
        Err(Ok(Error::BadAddress.into()))
    );
    assert_eq!(
        s.guard.try_set_depth_oracle(&me),
        Err(Ok(Error::BadAddress.into()))
    );
    assert_eq!(
        s.guard.try_set_depth_oracle(&s.prices.address),
        Err(Ok(Error::BadAddress.into()))
    );

    let mut cfg = guard_cfg(&s, -1);
    assert_eq!(
        s.guard.try_set_asset(&s.asset, &cfg),
        Err(Ok(Error::BadMinimum.into()))
    );
    cfg.min_exit_usd = crate::MAX_EXIT_USD + 1;
    assert_eq!(
        s.guard.try_set_asset(&s.asset, &cfg),
        Err(Ok(Error::BadMinimum.into()))
    );
    assert_eq!(s.guard.asset_guard(&s.asset), None);
}

#[test]
fn asset_list_is_capped() {
    let s = setup();
    s.env.mock_all_auths();
    s.guard.set_asset(&s.asset, &guard_cfg(&s, 0));
    for _ in 1..MAX_ASSETS {
        let a = Asset::Stellar(Address::generate(&s.env));
        s.guard.set_asset(&a, &guard_cfg(&s, 0));
    }
    let extra = Asset::Stellar(Address::generate(&s.env));
    assert_eq!(
        s.guard.try_set_asset(&extra, &guard_cfg(&s, 0)),
        Err(Ok(Error::TooManyAssets.into()))
    );
    // Replacing an existing entry still works at the cap.
    s.guard.set_asset(&s.asset, &guard_cfg(&s, usd(5)));
    assert_eq!(s.guard.asset_guard(&s.asset).unwrap().min_exit_usd, usd(5));
}

#[test]
fn price_reads_renew_the_guards_storage() {
    use soroban_sdk::testutils::storage::Instance as _;
    let s = guarded(usd(100_000));
    publish(&s, &s.asset, usd(271_086), NOW - 30, 24);
    // Let most of the storage lifetime run out.
    let seq = s.env.ledger().sequence();
    s.env
        .ledger()
        .with_mut(|l| l.sequence_number = seq + 25 * 17_280);
    let before = s
        .env
        .as_contract(&s.guard.address, || s.env.storage().instance().get_ttl());
    assert!(before < 7 * 17_280);
    s.guard.lastprice(&s.asset);
    let after = s
        .env
        .as_contract(&s.guard.address, || s.env.storage().instance().get_ttl());
    assert!(after >= 29 * 17_280, "ttl {after}");
}
