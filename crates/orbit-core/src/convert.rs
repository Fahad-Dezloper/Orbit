//! Converting XLM proceeds to USD.
//!
//! A venue that pays in XLM (an SDEX/XLM book, an XLM-paired pool) is only worth, to a
//! liquidator who owes USDC, the USDC that its XLM fetches when sold. Valuing it at the
//! XLM/USDC mid ignores that second sale, and for a large exit the second sale is not small:
//! selling a few million XLM walks the XLM/USDC book well below its mid.
//!
//! [`XlmExit`] holds the XLM/USDC book seen from a seller of XLM, and [`xlm_route_exit`]
//! sizes the XLM-paid part of an asset's exit so that the **combined** average price (asset
//! sold for XLM, then XLM sold for USDC) stays within the band:
//!
//! `usdc_received / asset_sold >= reference_usd * (1 - band)`.
//!
//! It does this by shrinking the band used on the XLM-paid venues until the converted
//! proceeds clear the floor. Every rounding lowers the figure.

use serde::{Deserialize, Serialize};

use crate::band::Band;
use crate::book::{Ask, Bid, ExitQuote, OrderBook};
use crate::error::CoreError;
use crate::fixed::Fx;

/// The XLM/USDC book from the side of a seller of XLM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct XlmExit {
    /// USD per XLM at the mid of the book. Prices XLM venues for the reference.
    pub mid_usd: Fx,
    /// BASE = XLM, COUNTER = USDC: bids buy XLM and pay USDC. Best first.
    pub book: OrderBook,
}

impl XlmExit {
    /// Builds from the book of **USDC priced in XLM** (`selling = USDC`, `buying = XLM`), the
    /// way Horizon returns it for that pair. Its asks sell USDC for XLM, which is exactly
    /// where a seller of XLM gets filled.
    ///
    /// An ask of `(p XLM per USDC, a USDC)` becomes a bid of `(1/p USDC per XLM, a USDC)`.
    /// `1/p` is rounded down, so each XLM is credited with no more USDC than the offer pays.
    /// Fails if the book is one-sided, like the mid it replaces.
    pub fn from_usdc_xlm_book(book: &OrderBook) -> Result<XlmExit, CoreError> {
        book.validate()?;
        let mid_usd = Fx::ONE.div_down(book.mid()?)?;
        let mut bids = Vec::with_capacity(book.asks.len());
        for a in &book.asks {
            let price = Fx::ONE.div_down(a.price)?;
            // A price under 1e-7 USDC per XLM is dust; skip it as Horizon reads do.
            if price.is_zero() || a.amount_base.is_zero() {
                continue;
            }
            bids.push(Bid {
                price,
                amount_counter: a.amount_base,
            });
        }
        let mut asks = Vec::with_capacity(book.bids.len());
        for b in &book.bids {
            // A bid of (p XLM per USDC, a XLM) sells a XLM at 1/p USDC each.
            asks.push(Ask {
                price: Fx::ONE.div_up(b.price)?,
                amount_base: b.amount_counter,
            });
        }
        let inverted = OrderBook { bids, asks };
        inverted.validate()?;
        Ok(XlmExit {
            mid_usd,
            book: inverted,
        })
    }

    /// USDC received for selling `xlm` into the book, best bid first, rounded down. XLM the
    /// book cannot absorb is left unsold and counts for nothing.
    pub fn usdc_for(&self, xlm: Fx) -> Result<Fx, CoreError> {
        let mut left = xlm;
        let mut usdc = Fx::ZERO;
        for bid in &self.book.bids {
            if left.is_zero() {
                break;
            }
            // XLM this level absorbs, rounded up: the level fills sooner, never later.
            let level_xlm = bid.amount_counter.div_up(bid.price)?;
            if left >= level_xlm {
                usdc = usdc.checked_add(bid.amount_counter)?;
                left = left.checked_sub(level_xlm)?;
            } else {
                usdc = usdc.checked_add(left.mul_down(bid.price)?.min(bid.amount_counter))?;
                left = Fx::ZERO;
            }
        }
        Ok(usdc)
    }

    /// The most USDC the book can pay at all.
    pub fn capacity_usdc(&self) -> Result<Fx, CoreError> {
        self.book
            .bids
            .iter()
            .try_fold(Fx::ZERO, |t, b| t.checked_add(b.amount_counter))
    }
}

/// The XLM-paid part of one asset's exit at one band, after conversion to USDC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct XlmRoute {
    /// Band applied on the XLM-paid venues, at most the requested band. `None` when no
    /// positive band keeps the combined price within the requested one.
    pub asset_band: Option<Band>,
    /// One quote per XLM-paid venue, in the order the caller gave them, at `asset_band`.
    pub quotes: Vec<ExitQuote>,
    /// XLM raised across those venues.
    pub xlm: Fx,
    /// USDC that XLM fetches, rounded down.
    pub usd: Fx,
    /// `usd / xlm` rounded down (the mid when nothing was raised). Valuing each venue's XLM
    /// at this rate sums to at most `usd`.
    pub usd_per_xlm: Fx,
}

/// Sizes the XLM-paid venues of an asset so that selling the asset for XLM and then the XLM
/// for USDC stays within `band` of `reference_usd` on average.
///
/// `exit_at(b)` returns each XLM-paid venue's exit at band `b` (measured from the reference
/// in XLM). The search finds the largest band `b <= band`, to the basis point, whose
/// converted proceeds satisfy `usd >= floor(reference_usd, band) * asset_sold`. Exits grow
/// with the band and both sales' average prices fall with size, so the check is monotone
/// in `b`; a result is only ever returned after the check has passed on it, so even a
/// non-monotone venue cannot produce a figure that breaks the band.
pub fn xlm_route_exit<E, F>(
    conv: &XlmExit,
    reference_usd: Fx,
    band: Band,
    mut exit_at: F,
) -> Result<XlmRoute, E>
where
    E: From<CoreError>,
    F: FnMut(Band) -> Result<Vec<ExitQuote>, E>,
{
    let floor_usd = band.floor(reference_usd)?;
    let mut check = |bps: u32| -> Result<Option<XlmRoute>, E> {
        let b = Band::new(bps)?;
        let quotes = exit_at(b)?;
        let mut xlm = Fx::ZERO;
        let mut sold = Fx::ZERO;
        for q in &quotes {
            xlm = xlm.checked_add(q.counter_raised)?;
            sold = sold.checked_add(q.base_sold)?;
        }
        let usd = conv.usdc_for(xlm)?;
        if usd < floor_usd.mul_up(sold)? {
            return Ok(None);
        }
        let usd_per_xlm = if xlm.is_zero() {
            conv.mid_usd
        } else {
            usd.div_down(xlm)?
        };
        Ok(Some(XlmRoute {
            asset_band: Some(b),
            quotes,
            xlm,
            usd,
            usd_per_xlm,
        }))
    };
    if let Some(r) = check(band.bps())? {
        return Ok(r);
    }
    // Largest passing band in [1, band - 1]; `hi` is known to fail.
    let (mut lo, mut hi) = (0u32, band.bps());
    let mut best = None;
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        match check(mid)? {
            Some(r) => {
                lo = mid;
                best = Some(r);
            }
            None => hi = mid,
        }
    }
    Ok(best.unwrap_or(XlmRoute {
        asset_band: None,
        quotes: Vec::new(),
        xlm: Fx::ZERO,
        usd: Fx::ZERO,
        usd_per_xlm: conv.mid_usd,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amm::CpPool;

    fn fx(s: &str) -> Fx {
        s.parse().unwrap()
    }

    /// USDC priced in XLM, as Horizon returns it. `asks` are (XLM per USDC, USDC).
    fn usdc_xlm(bids: &[(&str, &str)], asks: &[(&str, &str)]) -> OrderBook {
        OrderBook {
            bids: bids
                .iter()
                .map(|(p, a)| Bid {
                    price: fx(p),
                    amount_counter: fx(a),
                })
                .collect(),
            asks: asks
                .iter()
                .map(|(p, a)| Ask {
                    price: fx(p),
                    amount_base: fx(a),
                })
                .collect(),
        }
    }

    #[test]
    fn inverts_asks_into_xlm_bids() {
        // 8 XLM per USDC = 0.125 USDC per XLM; 10 XLM per USDC = 0.1.
        let c = XlmExit::from_usdc_xlm_book(&usdc_xlm(
            &[("7.9", "790")],
            &[("8", "100"), ("10", "1000")],
        ))
        .unwrap();
        assert_eq!(c.book.bids[0].price, fx("0.125"));
        assert_eq!(c.book.bids[1].price, fx("0.1"));
        assert_eq!(c.capacity_usdc().unwrap(), fx("1100"));
        // 800 XLM fills the first level exactly; 100 more at 0.1.
        assert_eq!(c.usdc_for(fx("800")).unwrap(), fx("100"));
        assert_eq!(c.usdc_for(fx("900")).unwrap(), fx("110"));
        // More XLM than the book holds fetches only what the book pays.
        assert_eq!(c.usdc_for(fx("1000000")).unwrap(), fx("1100"));
    }

    #[test]
    fn one_sided_conversion_book_fails_closed() {
        assert_eq!(
            XlmExit::from_usdc_xlm_book(&usdc_xlm(&[("7.9", "790")], &[])),
            Err(CoreError::NoMid)
        );
    }

    #[test]
    fn no_bids_for_xlm_means_xlm_venues_count_zero() {
        // Every USDC offer was dust, so nobody pays USDC for XLM: the XLM venues are
        // worth nothing to a seller who needs USDC.
        let conv = XlmExit {
            mid_usd: fx("0.125"),
            book: OrderBook::default(),
        };
        let pool = CpPool {
            reserve_asset: fx("10"),
            reserve_counter: fx("4800000"),
            fee_bps: 30,
        };
        let r = xlm_route_exit::<CoreError, _>(&conv, fx("60000"), Band::TEN_PCT, |b| {
            Ok(vec![pool.exit_against(fx("480000"), b)?])
        })
        .unwrap();
        assert_eq!(r.usd, Fx::ZERO);
        assert!(r.quotes.iter().all(|q| q.counter_raised.is_zero()));
    }

    #[test]
    fn small_exit_keeps_the_full_band() {
        // A deep conversion book: the second sale costs almost nothing, so a tight-ish
        // asset band survives and the value is close to the mid valuation.
        let conv =
            XlmExit::from_usdc_xlm_book(&usdc_xlm(&[("8.01", "1000")], &[("8", "10000000")]))
                .unwrap();
        let pool = CpPool {
            reserve_asset: fx("10"),
            reserve_counter: fx("4800000"),
            fee_bps: 30,
        };
        let r = xlm_route_exit::<CoreError, _>(&conv, fx("60000"), Band::TEN_PCT, |b| {
            Ok(vec![pool.exit_against(fx("480000"), b)?])
        })
        .unwrap();
        // The conversion fills at 0.125, above the mid, so the band survives up to the
        // rounding of the floor, and the value matches the mid valuation within 0.1%.
        assert!(r.asset_band.unwrap() >= Band::new(990).unwrap());
        assert!(r.usd_per_xlm >= fx("0.1249999"));
        let naive = pool.exit_against(fx("480000"), Band::TEN_PCT).unwrap();
        let naive_usd = naive.counter_raised.mul_down(conv.mid_usd).unwrap();
        assert!(r.usd >= naive_usd.mul_bps_down(9_990).unwrap());
    }

    #[test]
    fn solvbtc_shaped_large_xlm_exit_against_finite_usdc_book() {
        // SolvBTC at about $60,000, XLM at $0.125: reference 480,000 XLM per SolvBTC. One
        // XLM pool holding 50 SolvBTC and 24M XLM: at 10% it pays out about 2.3M XLM.
        let reference_usd = fx("60000");
        let reference_xlm = fx("480000");
        let pool = CpPool {
            reserve_asset: fx("50"),
            reserve_counter: fx("24000000"),
            fee_bps: 30,
        };
        // A finite USDC book for XLM: $250K spread from the mid down to 20% below it.
        let conv = XlmExit::from_usdc_xlm_book(&usdc_xlm(
            &[("7.99", "1000")],
            &[
                ("8.0", "40000"),
                ("8.1", "40000"),
                ("8.3", "40000"),
                ("8.6", "40000"),
                ("9.0", "40000"),
                ("10.0", "50000"),
            ],
        ))
        .unwrap();

        // Before: XLM proceeds at 10% valued at the mid.
        let naive = pool.exit_against(reference_xlm, Band::TEN_PCT).unwrap();
        let naive_usd = naive.counter_raised.mul_down(conv.mid_usd).unwrap();
        // The naive figure is more than the whole conversion book can pay.
        assert!(naive_usd > conv.capacity_usdc().unwrap());

        let r = xlm_route_exit::<CoreError, _>(&conv, reference_usd, Band::TEN_PCT, |b| {
            Ok(vec![pool.exit_against(reference_xlm, b)?])
        })
        .unwrap();
        let band = r.asset_band.unwrap();
        assert!(band < Band::TEN_PCT, "asset band {band:?} should shrink");
        assert!(r.usd < naive_usd);
        assert!(r.usd <= conv.capacity_usdc().unwrap());
        assert!(r.usd > Fx::ZERO);
        // Combined average: USDC received per SolvBTC sold stays at or above the floor.
        let sold = r.quotes[0].base_sold;
        let floor = Band::TEN_PCT.floor(reference_usd).unwrap();
        assert!(r.usd >= floor.mul_up(sold).unwrap());
        // Valuing the venue at the effective rate never exceeds the converted USDC.
        assert!(r.quotes[0].counter_raised.mul_down(r.usd_per_xlm).unwrap() <= r.usd);
        // One basis point more would break the combined band (the search is tight).
        let wider = Band::new(band.bps() + 1).unwrap();
        let q = pool.exit_against(reference_xlm, wider).unwrap();
        assert!(conv.usdc_for(q.counter_raised).unwrap() < floor.mul_up(q.base_sold).unwrap());
    }

    #[test]
    fn errors_from_the_venue_propagate() {
        let conv = XlmExit {
            mid_usd: fx("0.125"),
            book: OrderBook::default(),
        };
        let r = xlm_route_exit::<CoreError, _>(&conv, fx("1"), Band::TWO_PCT, |_| {
            Err(CoreError::UnsortedBook)
        });
        assert_eq!(r, Err(CoreError::UnsortedBook));
    }
}
