//! One measurement pass for one asset across every venue: its SDEX books and its pinned
//! Soroban AMM pools.
//!
//! 1. Read every venue. A pool that fails on-chain verification is left out and noted.
//! 2. Take each venue's own price and its depth at that price.
//! 3. Choose one reference price for the asset from venues with real depth
//!    ([`consensus_reference`]). No venue is its own reference.
//! 4. Measure every venue's exit from that reference, at every band, and sum them.

use orbit_core::{
    consensus_reference, curve_bands, deviation_bps, filter_bids, AssetDepth, Band, CpPool,
    CurvePoint, ExitQuote, Fx, OfferFilter, OrderBook, QuotedPool, Reference, Thresholds, Venue,
    VenueExit, VenueMid,
};
use serde::{Deserialize, Serialize};

use crate::counters::{CounterPrice, CounterPrices};
use crate::error::IngestError;
use crate::horizon::{Horizon, Side};
use crate::pools::{read_pool_state, Counter, PoolSpec, PoolState};
use crate::registry::Asset;
use crate::soroban::{SorobanRpc, Token};

/// A venue whose mid sits further than this from the reference is called out in the notes.
pub const DEVIATION_NOTE_BPS: i64 = 200;

#[derive(Clone, Debug)]
pub struct MeasureConfig {
    pub bands: Vec<Band>,
    pub thresholds: Thresholds,
    /// Per-offer filters on SDEX bids. Off by default.
    pub offer_filter: OfferFilter,
}

impl Default for MeasureConfig {
    fn default() -> Self {
        MeasureConfig {
            bands: Band::STANDARD.to_vec(),
            thresholds: Thresholds::default(),
            offer_filter: OfferFilter::default(),
        }
    }
}

/// Replaces a book's bids with the offers that pass `filter`; returns notes on what was
/// removed.
fn filter_book(
    h: &Horizon,
    asset: &Asset,
    counter: &Side<'_>,
    latest_ledger: u64,
    book: &mut OrderBook,
    filter: &OfferFilter,
    label: &str,
) -> Result<Vec<String>, IngestError> {
    let mut notes = Vec::new();
    let read = h.bid_offers(asset, counter, latest_ledger)?;
    let (bids, stats) = filter_bids(read.offers, filter)?;
    book.bids = bids;
    if stats.too_young > 0 {
        notes.push(format!(
            "{label}: {} of {} bid offers younger than {}s not counted ({} in the counter asset)",
            stats.too_young, stats.offers, filter.min_age_secs, stats.dropped_young_counter
        ));
    }
    if !stats.capped_counter.is_zero() {
        notes.push(format!(
            "{label}: {} in the counter asset above the {}bps per-account share not counted",
            stats.capped_counter, filter.max_seller_share_bps
        ));
    }
    if read.truncated {
        notes.push(format!(
            "{label}: more bid offers than were read; the rest are not counted"
        ));
    }
    Ok(notes)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AssetReport {
    pub code: String,
    pub issuer: String,
    /// The price every band was measured from, or `None` if no venue had enough depth to
    /// set one (then every figure is zero).
    pub reference: Option<Reference>,
    /// Each venue's own price and depth, before the reference was applied.
    pub venue_mids: Vec<VenueMid>,
    pub depths: Vec<AssetDepth>,
    /// Facts a reader needs to interpret the figure, e.g. a one-sided book.
    pub notes: Vec<String>,
    /// Venues actually read (two SDEX books plus every pool that passed verification).
    #[serde(default)]
    pub venues_read: usize,
    /// Total exit across all venues at each band of `orbit_core::CURVE_BPS`, from the same
    /// reference. Empty when there is no reference.
    #[serde(default)]
    pub curve: Vec<CurvePoint>,
    /// False if any pinned venue could not be read (for example the RPC rate-limited the
    /// run). An incomplete report understates depth for reasons unrelated to the market, so
    /// it is kept for the record but never used as a sample in the 24h window.
    #[serde(default = "complete_by_default")]
    pub complete: bool,
}

fn complete_by_default() -> bool {
    true
}

/// USD per XLM from the XLM/USDC SDEX book. Fails closed if the book is one-sided.
pub fn xlm_usd(h: &Horizon, usdc: &Asset) -> Result<Fx, IngestError> {
    // Book of USDC priced in XLM: price = XLM per USDC.
    let book = h.order_book(usdc, &Side::Native)?;
    let xlm_per_usdc = book.mid()?;
    Ok(Fx::ONE.div_down(xlm_per_usdc)?)
}

enum Source {
    Book(OrderBook),
    Pool(CpPool),
    Quoted(QuotedPool),
}

struct Leg {
    venue: Venue,
    label: String,
    usd_per_counter: Fx,
    source: Source,
}

impl Leg {
    /// The venue's own price in COUNTER units, if it has one.
    fn own_mid(&self) -> Option<Fx> {
        match &self.source {
            Source::Book(b) => b.mid().ok(),
            Source::Pool(p) if p.reserve_asset.is_zero() || p.reserve_counter.is_zero() => None,
            Source::Pool(p) => p.mid().ok(),
            Source::Quoted(q) => q.mid().ok().filter(|m| !m.is_zero()),
        }
    }

    fn exit_against(&self, reference: Fx, band: Band) -> Result<ExitQuote, IngestError> {
        Ok(match &self.source {
            Source::Book(b) => b.exit(reference, band)?,
            Source::Pool(p) => p.exit_against(reference, band)?,
            Source::Quoted(q) => q.exit_against(reference, band)?,
        })
    }
}

/// How a pinned pool's counter resolves for this run: the token to verify it against and
/// its USD price, or why the pool is not read at all.
pub enum CounterPlan<'a> {
    Read {
        token: Token<'a>,
        usd: Fx,
    },
    /// Not counted. `transient` marks the report incomplete.
    Skip {
        reason: String,
        transient: bool,
    },
}

/// Resolves a pool's counter. A declared counter token without a price is never valued at
/// a guess: its pools are skipped.
pub fn plan_counter<'a>(
    counter: &Counter,
    usdc: &'a Asset,
    xlm_usd: Fx,
    counters: &'a CounterPrices,
) -> CounterPlan<'a> {
    match counter {
        Counter::Usdc => CounterPlan::Read {
            token: Token::Credit(usdc),
            usd: Fx::ONE,
        },
        Counter::Xlm => CounterPlan::Read {
            token: Token::Native,
            usd: xlm_usd,
        },
        Counter::Token(code) => match counters.get(code) {
            Some(q) => match &q.price {
                CounterPrice::Usd(p) if !p.is_zero() => CounterPlan::Read {
                    token: Token::Credit(&q.token),
                    usd: *p,
                },
                CounterPrice::Usd(_) => CounterPlan::Skip {
                    reason: format!("{code} priced at zero"),
                    transient: false,
                },
                CounterPrice::Unavailable { reason, transient } => CounterPlan::Skip {
                    reason: format!("no USD price for {code}: {reason}"),
                    transient: *transient,
                },
            },
            None => CounterPlan::Skip {
                reason: format!("no USD price for {code}: not priced in this run"),
                transient: true,
            },
        },
    }
}

/// Measures one asset across its SDEX books and, when `rpc` is given, its pinned pools.
/// Pools against a declared counter token are valued at that token's price in `counters`;
/// without one they are not counted.
#[allow(clippy::too_many_arguments)]
pub fn measure_asset(
    h: &Horizon,
    rpc: Option<&SorobanRpc>,
    asset: &Asset,
    usdc: &Asset,
    pools: &[PoolSpec],
    xlm_usd: Fx,
    counters: &CounterPrices,
    cfg: &MeasureConfig,
) -> Result<AssetReport, IngestError> {
    let mut notes = Vec::new();
    let mut complete = true;
    let mut mine: Vec<(&PoolSpec, Token<'_>, Fx)> = Vec::new();
    if rpc.is_some() {
        for spec in pools.iter().filter(|p| p.asset == asset.code) {
            match plan_counter(&spec.counter, usdc, xlm_usd, counters) {
                CounterPlan::Read { token, usd } => mine.push((spec, token, usd)),
                CounterPlan::Skip { reason, transient } => {
                    let short = spec.contract.get(..8).unwrap_or(&spec.contract);
                    notes.push(format!("{} {short}: not counted ({reason})", spec.label()));
                    if transient {
                        complete = false;
                    }
                }
            }
        }
    }
    // Both books and every pool are fetched at the same time.
    let (usdc_book, xlm_book, pool_reads) = std::thread::scope(|s| {
        // A contract-only token has no SDEX order book.
        let classic = !asset.is_contract();
        let usdc_book = s.spawn(move || {
            classic
                .then(|| h.order_book(asset, &Side::Credit(usdc)))
                .transpose()
        });
        let xlm_book = s.spawn(move || {
            classic
                .then(|| h.order_book(asset, &Side::Native))
                .transpose()
        });
        let pool_handles: Vec<_> = mine
            .iter()
            .map(|&(spec, token, _)| {
                s.spawn(move || match rpc {
                    Some(rpc) => read_pool_state(rpc, spec, asset, token),
                    None => Err(IngestError::Registry("no RPC".into())),
                })
            })
            .collect();
        let panicked = || IngestError::Registry("venue read panicked".into());
        (
            usdc_book.join().unwrap_or_else(|_| Err(panicked())),
            xlm_book.join().unwrap_or_else(|_| Err(panicked())),
            pool_handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(panicked())))
                .collect::<Vec<_>>(),
        )
    });
    let mut usdc_book = usdc_book?;
    let mut xlm_book = xlm_book?;
    if cfg.offer_filter.is_active() && (usdc_book.is_some() || xlm_book.is_some()) {
        let latest = h.latest_ledger()?;
        if let Some(book) = usdc_book.as_mut() {
            let side = Side::Credit(usdc);
            notes.extend(filter_book(
                h,
                asset,
                &side,
                latest,
                book,
                &cfg.offer_filter,
                "SDEX/USDC",
            )?);
        }
        if let Some(book) = xlm_book.as_mut() {
            notes.extend(filter_book(
                h,
                asset,
                &Side::Native,
                latest,
                book,
                &cfg.offer_filter,
                "SDEX/XLM",
            )?);
        }
    }
    let mut legs = Vec::new();
    if let Some(book) = usdc_book {
        legs.push(Leg {
            venue: Venue::Sdex {
                counter: "USDC".into(),
            },
            label: "SDEX/USDC".into(),
            usd_per_counter: Fx::ONE,
            source: Source::Book(book),
        });
    }
    if let Some(book) = xlm_book {
        legs.push(Leg {
            venue: Venue::Sdex {
                counter: "XLM".into(),
            },
            label: "SDEX/XLM".into(),
            usd_per_counter: xlm_usd,
            source: Source::Book(book),
        });
    }
    {
        for (&(spec, _, usd_per_counter), read) in mine.iter().zip(pool_reads) {
            let short = spec.contract.get(..8).unwrap_or(&spec.contract);
            let label = format!("{} {short}", spec.label());
            if read.is_err() {
                complete = false;
            }
            match read {
                Ok(pool) => legs.push(Leg {
                    venue: Venue::Amm {
                        protocol: spec.protocol.name().into(),
                        pool: spec.contract.clone(),
                        counter: spec.counter.code().into(),
                    },
                    label,
                    usd_per_counter,
                    source: match pool {
                        PoolState::ConstantProduct(p) => Source::Pool(p),
                        PoolState::Quoted(q) => Source::Quoted(q),
                    },
                }),
                Err(e) => notes.push(format!("{label}: left out ({e})")),
            }
        }
    }

    // Each venue's own price and its depth at that price, in USD.
    let widest = cfg
        .bands
        .iter()
        .copied()
        .max()
        .unwrap_or(Band::TWENTY_FIVE_PCT);
    let mut mids = Vec::new();
    for leg in &legs {
        match leg.own_mid() {
            Some(mid) => {
                let depth = leg.exit_against(mid, widest)?.counter_raised;
                mids.push(VenueMid {
                    label: leg.label.clone(),
                    mid_usd: mid.mul_down(leg.usd_per_counter)?,
                    depth_usd: depth.mul_down(leg.usd_per_counter)?,
                });
            }
            None => {
                if let Source::Book(b) = &leg.source {
                    if !b.bids.is_empty() {
                        notes.push(format!(
                            "{}: bids but no asks, so no price of its own",
                            leg.label
                        ));
                    }
                }
            }
        }
    }

    let reference = consensus_reference(&mids, cfg.thresholds.dead_below);
    let mut by_venue = Vec::new();
    let mut curve = Vec::new();
    match &reference {
        None => {
            notes.push(format!(
                "no venue has ${} of depth at its own price; no reference, counted as zero",
                cfg.thresholds.dead_below.raw() / 10_000_000
            ));
            for leg in &legs {
                for &b in &cfg.bands {
                    by_venue.push(VenueExit::new(
                        leg.venue.clone(),
                        b,
                        ExitQuote::default(),
                        leg.usd_per_counter,
                    )?);
                }
            }
        }
        Some(r) => {
            for band in curve_bands()? {
                let mut total = Fx::ZERO;
                for leg in &legs {
                    let reference_counter = r.price_usd.div_up(leg.usd_per_counter)?;
                    let q = leg.exit_against(reference_counter, band)?;
                    total = total.checked_add(q.counter_raised.mul_down(leg.usd_per_counter)?)?;
                }
                curve.push(CurvePoint {
                    band,
                    exit_usd: total,
                });
            }
            for m in &mids {
                let d = deviation_bps(m.mid_usd, r.price_usd)?;
                if d.abs() > DEVIATION_NOTE_BPS {
                    let side = if d < 0 { "below" } else { "above" };
                    let thin = if r.qualifying.contains(&m.label) {
                        ""
                    } else {
                        " (too thin to set the reference)"
                    };
                    notes.push(format!(
                        "{}: own price {}.{:02}% {side} the reference{thin}",
                        m.label,
                        d.abs() / 100,
                        d.abs() % 100
                    ));
                }
            }
            for leg in &legs {
                // Reference in this venue's counter units, rounded up: a higher reference
                // can only lower measured depth.
                let reference_counter = r.price_usd.div_up(leg.usd_per_counter)?;
                for &b in &cfg.bands {
                    by_venue.push(VenueExit::new(
                        leg.venue.clone(),
                        b,
                        leg.exit_against(reference_counter, b)?,
                        leg.usd_per_counter,
                    )?);
                }
            }
        }
    }

    let mut depths = Vec::with_capacity(cfg.bands.len());
    for &b in &cfg.bands {
        let venues: Vec<VenueExit> = by_venue.iter().filter(|v| v.band == b).cloned().collect();
        depths.push(AssetDepth::combine(
            asset.code.clone(),
            b,
            venues,
            &cfg.thresholds,
        )?);
    }
    Ok(AssetReport {
        code: asset.code.clone(),
        issuer: asset.identity().to_string(),
        reference,
        venue_mids: mids,
        depths,
        notes,
        venues_read: legs.len(),
        curve,
        complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::counters::CounterQuote;

    fn usdc() -> Asset {
        Asset {
            code: "USDC".into(),
            issuer: "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN".into(),
            home_domain: "centre.io".into(),
            name: String::new(),
            contract: None,
        }
    }

    fn susd() -> Asset {
        Asset {
            code: "sUSD".into(),
            issuer: "GCHW7CWI7GMIYQYFXMFJNJX5645XGWIINIAEQK3SABQO6CAYL5T7JYIH".into(),
            home_domain: "synt.tech".into(),
            name: String::new(),
            contract: None,
        }
    }

    fn prices(price: CounterPrice) -> CounterPrices {
        let mut m = CounterPrices::new();
        m.insert(
            "sUSD".into(),
            CounterQuote {
                token: susd(),
                price,
            },
        );
        m
    }

    fn fx(s: &str) -> Fx {
        s.parse().unwrap()
    }

    #[test]
    fn usdc_and_xlm_pools_keep_their_prices() {
        let (u, none) = (usdc(), CounterPrices::new());
        match plan_counter(&Counter::Usdc, &u, fx("0.12"), &none) {
            CounterPlan::Read { usd, .. } => assert_eq!(usd, Fx::ONE),
            CounterPlan::Skip { .. } => panic!("USDC skipped"),
        }
        match plan_counter(&Counter::Xlm, &u, fx("0.12"), &none) {
            CounterPlan::Read { usd, token } => {
                assert_eq!(usd, fx("0.12"));
                assert!(matches!(token, Token::Native));
            }
            CounterPlan::Skip { .. } => panic!("XLM skipped"),
        }
    }

    #[test]
    fn a_priced_counter_is_read_at_its_own_price_and_token() {
        let (u, p) = (usdc(), prices(CounterPrice::Usd(fx("0.9901457"))));
        match plan_counter(&Counter::Token("sUSD".into()), &u, fx("0.12"), &p) {
            CounterPlan::Read { usd, token } => {
                assert_eq!(usd, fx("0.9901457"));
                assert!(matches!(token, Token::Credit(a) if a.issuer == susd().issuer));
            }
            CounterPlan::Skip { reason, .. } => panic!("skipped: {reason}"),
        }
    }

    #[test]
    fn a_counter_without_a_price_is_never_valued_at_a_guess() {
        let u = usdc();
        let sus = Counter::Token("sUSD".into());
        // The price pool could not be read: pools skipped, report incomplete.
        let unread = prices(CounterPrice::Unavailable {
            reason: "rpc timed out".into(),
            transient: true,
        });
        assert!(matches!(
            plan_counter(&sus, &u, fx("0.12"), &unread),
            CounterPlan::Skip {
                transient: true,
                ..
            }
        ));
        // The price pool is too thin: pools skipped, report still complete.
        let thin = prices(CounterPrice::Unavailable {
            reason: "pays only 7 USDC".into(),
            transient: false,
        });
        match plan_counter(&sus, &u, fx("0.12"), &thin) {
            CounterPlan::Skip { reason, transient } => {
                assert!(!transient);
                assert!(
                    reason.contains("sUSD") && reason.contains("7 USDC"),
                    "{reason}"
                );
            }
            CounterPlan::Read { .. } => panic!("thin counter was valued"),
        }
        // A zero price or no entry at all: skipped as well.
        let zero = prices(CounterPrice::Usd(Fx::ZERO));
        assert!(matches!(
            plan_counter(&sus, &u, fx("0.12"), &zero),
            CounterPlan::Skip { .. }
        ));
        assert!(matches!(
            plan_counter(&sus, &u, fx("0.12"), &CounterPrices::new()),
            CounterPlan::Skip {
                transient: true,
                ..
            }
        ));
    }
}
