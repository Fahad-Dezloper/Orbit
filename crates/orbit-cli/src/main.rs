//! `orbit` command-line interface.
//!
//! ```text
//! orbit measure                # exit liquidity for every registered asset, all venues
//! orbit measure --json         # machine-readable output
//! orbit measure --asset USTRY  # one asset
//! orbit measure --no-amm       # SDEX order books only
//! orbit pools                  # on-chain pools for registered assets not yet pinned
//! orbit pools --fail-on-new    # exit 2 if a measurable unpinned pool exists (for CI)
//! ```
//!
//! Read-only. Never signs or submits anything.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use orbit_core::OfferFilter;
use orbit_core::{Band, Fx};
use orbit_ingest::discover::{discover, pin_toml, Discovery, DEFAULT_MIN_USD};
use orbit_ingest::lenders::exposure;
use orbit_ingest::measure::xlm_usd;
use orbit_ingest::run::{measure_all, Run, RunOptions};
use orbit_ingest::soroban::{SorobanRpc, DEFAULT_MAINNET_RPC};
use orbit_ingest::{Horizon, MeasureConfig, Registry};

#[derive(Parser)]
#[command(
    name = "orbit",
    version,
    about = "Exit-liquidity measurement for Stellar real-world assets"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Measure exit liquidity on mainnet SDEX books and Soroban AMM pools (read-only).
    Measure {
        /// Path to the asset registry.
        #[arg(long, default_value = "assets.toml")]
        registry: PathBuf,
        /// Horizon base URL.
        #[arg(long, default_value = "https://horizon.stellar.org")]
        horizon: String,
        /// Soroban RPC URL (mainnet). Only simulations are sent; nothing is submitted.
        #[arg(long, default_value = DEFAULT_MAINNET_RPC)]
        rpc: String,
        /// Skip Soroban AMM pools and measure SDEX order books only.
        #[arg(long)]
        no_amm: bool,
        /// Only measure this asset code.
        #[arg(long)]
        asset: Option<String>,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Skip the SEP-1 issuer check (offline testing only).
        #[arg(long)]
        skip_sep1: bool,
        /// Count an SDEX bid only once it has rested this many seconds (0 = every bid).
        /// Repricing resets an offer's age, so this also discards active market makers.
        #[arg(long, default_value_t = 0)]
        min_offer_age_secs: u64,
        /// Count at most this share of SDEX bid depth from one account, in basis points
        /// (10000 = no limit).
        #[arg(long, default_value_t = 10_000)]
        max_seller_share_bps: u32,
    },
    /// List on-chain AMM pools (Aquarius, Soroswap, Sushi v3, Curve) holding a registered
    /// asset that are not pinned in the registry (read-only).
    Pools {
        /// Path to the asset registry.
        #[arg(long, default_value = "assets.toml")]
        registry: PathBuf,
        /// Horizon base URL (for the XLM/USD price used in value estimates).
        #[arg(long, default_value = "https://horizon.stellar.org")]
        horizon: String,
        /// Soroban RPC URL (mainnet). Only simulations are sent; nothing is submitted.
        #[arg(long, default_value = DEFAULT_MAINNET_RPC)]
        rpc: String,
        /// Unpinned pools worth less than this many USD are counted as dust, not listed.
        #[arg(long, default_value_t = DEFAULT_MIN_USD)]
        min_usd: i128,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Exit with status 2 when an unpinned pool Orbit could measure is found.
        #[arg(long)]
        fail_on_new: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.cmd {
        Cmd::Pools {
            registry,
            horizon,
            rpc,
            min_usd,
            json,
            fail_on_new,
        } => pools(&registry, horizon, rpc, min_usd, json, fail_on_new),
        cmd => run(cmd).map(|()| ExitCode::SUCCESS),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn pools(
    registry: &PathBuf,
    horizon: String,
    rpc: String,
    min_usd: i128,
    json: bool,
    fail_on_new: bool,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let reg = Registry::from_toml(&std::fs::read_to_string(registry)?)?;
    let xlm = xlm_usd(&Horizon::new(horizon), &reg.usdc)?;
    let s = SorobanRpc::mainnet(rpc);
    s.check_network()?;
    let out = discover(&s, &reg, xlm, Fx::from_int(min_usd)?)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print_discovery(&out);
    }
    if fail_on_new && out.new_measurable() > 0 {
        eprintln!(
            "{} unpinned pool(s) Orbit could measure; pin them in the registry or raise --min-usd",
            out.new_measurable()
        );
        return Ok(ExitCode::from(2));
    }
    Ok(ExitCode::SUCCESS)
}

fn print_discovery(out: &Discovery) {
    println!(
        "XLM/USD {}   registered tokens {}\n",
        out.xlm_usd, out.registered_tokens
    );
    for s in &out.sources {
        let status = match &s.error {
            Some(e) => format!("error: {e}"),
            None if s.failed > 0 => format!("{} unreadable", s.failed),
            None => "ok".into(),
        };
        println!(
            "{:<9} {}  scanned {:>4}  pools with registered assets {:>4}  {}",
            s.source.name(),
            s.contract.get(..8).unwrap_or(&s.contract),
            s.scanned,
            s.matched,
            status
        );
    }
    println!(
        "\npinned and found {}   new {} ({} measurable)   below ${} {}   empty {}   unreadable {}",
        out.pinned_found,
        out.new_pools.len(),
        out.new_measurable(),
        out.min_usd.split('.').next().unwrap_or(&out.min_usd),
        out.dust,
        out.empty,
        out.unreadable.len()
    );
    if !out.new_pools.is_empty() {
        println!(
            "\n{:<9} {:<16} {:<57} {:<22} {:>12}  MEASURABLE",
            "PROTOCOL", "TYPE", "POOL", "TOKENS", "VALUE"
        );
    }
    for p in &out.new_pools {
        let pair: Vec<&str> = p.holdings.iter().map(|h| h.symbol.as_str()).collect();
        let value = p
            .tvl_usd
            .parse::<Fx>()
            .map(usd)
            .unwrap_or_else(|_| p.tvl_usd.clone());
        let value = if p.tvl_complete {
            value
        } else {
            format!(">={value}")
        };
        let measurable = match (&p.pin, &p.not_measurable) {
            (Some(spec), _) => format!("yes ({})", spec.label()),
            (None, Some(why)) => format!("no: {why}"),
            (None, None) => "no".into(),
        };
        println!(
            "{:<9} {:<16} {:<57} {:<22} {:>12}  {}",
            p.protocol.name(),
            p.pool_type,
            p.contract,
            pair.join("/"),
            value,
            measurable
        );
    }
    for p in &out.pinned_not_found {
        println!("pinned but not listed by any source: {p}");
    }
    for u in &out.unreadable {
        println!("unreadable: {u}");
    }
    let pins: Vec<String> = out
        .new_pools
        .iter()
        .filter_map(|p| p.pin.as_ref().map(pin_toml))
        .collect();
    if !pins.is_empty() {
        println!("\n# assets.toml entries for the measurable new pools (check before pinning):\n");
        println!("{}", pins.join("\n"));
    }
}

fn run(cmd: Cmd) -> Result<(), Box<dyn std::error::Error>> {
    let Cmd::Measure {
        registry,
        horizon,
        rpc,
        no_amm,
        asset,
        json,
        skip_sep1,
        min_offer_age_secs,
        max_seller_share_bps,
    } = cmd
    else {
        return Err("not a measure command".into());
    };
    let reg = Registry::from_toml(&std::fs::read_to_string(&registry)?)?;
    let h = Horizon::new(horizon);
    let soroban = if no_amm {
        None
    } else {
        let s = SorobanRpc::mainnet(rpc);
        s.check_network()?;
        Some(s)
    };
    let opts = RunOptions {
        only: asset,
        skip_sep1,
    };
    let cfg = MeasureConfig {
        offer_filter: OfferFilter {
            min_age_secs: min_offer_age_secs,
            max_seller_share_bps,
        },
        ..MeasureConfig::default()
    };
    cfg.offer_filter.validate()?;
    let out = measure_all(&h, soroban.as_ref(), &reg, &cfg, &opts)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print_table(&out);
    }
    Ok(())
}

fn usd(v: Fx) -> String {
    let whole = v.raw() / 10_000_000;
    let s = whole.to_string();
    let mut grouped = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("${grouped}")
}

/// A price to 4 decimal places, truncated.
fn price(v: Fx) -> String {
    let r = v.raw();
    format!("${}.{:04}", r / 10_000_000, (r % 10_000_000) / 1_000)
}

fn print_table(out: &Run) {
    println!("XLM/USD {}   ({})\n", out.xlm_usd, out.venues);
    println!("ASSET      REFERENCE     EXIT @2%    EXIT @10%    EXIT @25%  VERDICT @10%");
    for r in &out.reports {
        let at = |b: Band| r.depths.iter().find(|d| d.band == b);
        let cell = |b: Band| {
            at(b)
                .map(|d| usd(d.total_usd))
                .unwrap_or_else(|| "-".into())
        };
        let verdict = at(Band::TEN_PCT)
            .map(|d| format!("{:?}", d.verdict).to_lowercase())
            .unwrap_or_default();
        let reference = r
            .reference
            .as_ref()
            .map(|x| price(x.price_usd))
            .unwrap_or_else(|| "none".into());
        println!(
            "{:<9} {:>10} {:>12} {:>12} {:>12}  {}",
            r.code,
            reference,
            cell(Band::TWO_PCT),
            cell(Band::TEN_PCT),
            cell(Band::TWENTY_FIVE_PCT),
            verdict
        );
        if let Some(d) = at(Band::TEN_PCT) {
            for v in d.venues.iter().filter(|v| !v.usd.is_zero()) {
                let name = match &v.venue {
                    orbit_core::Venue::Sdex { counter } => format!("SDEX/{counter}"),
                    orbit_core::Venue::Amm {
                        protocol,
                        pool,
                        counter,
                    } => format!("{protocol}/{counter} {}", pool.get(..8).unwrap_or(pool)),
                };
                println!("          {:<28} {:>12} @10%", name, usd(v.usd));
            }
        }
        for n in &r.notes {
            println!("          note: {n}");
        }
    }
    for s in &out.skipped {
        println!("{:<9} skipped: {}", s.code, s.reason);
    }
    print_lenders(out);
}

/// Liquidation bonus the lender table compares against (5%).
const LENDER_BONUS_BPS: u32 = 500;

fn print_lenders(out: &Run) {
    if out.lenders.is_empty() && out.lenders_skipped.is_empty() {
        return;
    }
    println!(
        "\n{:<11} {:<9} {:<13} {:<8} {:>10} {:>12} {:>10}",
        "LENDER", "POOL", "STATUS", "ASSET", "SUPPLIED", "BORROWABLE", "EXIT @5%"
    );
    for l in &out.lenders {
        let Some(report) = out.reports.iter().find(|r| r.code == l.code) else {
            continue;
        };
        let Some(e) = exposure(l, report, LENDER_BONUS_BPS) else {
            println!(
                "{:<11} {:<9} {:<13} {:<8} no reference price",
                l.lender,
                l.contract.get(..8).unwrap_or(&l.contract),
                l.status,
                l.code
            );
            continue;
        };
        println!(
            "{:<11} {:<9} {:<13} {:<8} {:>10} {:>12} {:>10}{}",
            e.lender,
            e.contract.get(..8).unwrap_or(&e.contract),
            e.status,
            e.code,
            usd(e.supplied_usd),
            usd(e.borrowable_usd),
            e.exit_usd_at_bonus.map(usd).unwrap_or_else(|| "-".into()),
            if e.exceeds_exit { "  exceeds exit" } else { "" }
        );
    }
    for s in &out.lenders_skipped {
        println!("{:<11} skipped: {}", s.code, s.reason);
    }
}
