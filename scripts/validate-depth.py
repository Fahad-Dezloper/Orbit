#!/usr/bin/env python3
"""Check Orbit's published exit depth against independent routers' executable quotes.

For every asset in Orbit's latest run that has a reference price and a nonzero exit, and
for each chosen band (2% and 10% by default):

  1. take Orbit's exit at that band, in USD;
  2. convert it to a token amount: amount = exit_usd / reference_price;
  3. ask independent routers what selling that amount would return in USDC:
       - Stellar Broker  GET https://api.stellar.broker/quote  (strict send, no key)
       - Horizon         GET /paths/strict-send  (SDEX order books + classic AMM pools)
  4. report the router's implied average price drop,
         drop = 1 - quote_usd / (amount * reference),
     and whether the router did better (drop <= band) or worse (drop > band) than the band.

It also asks each router about Orbit's own claim as stated: selling the total `base_sold`
across Orbit's venues raises `total_usd`. That line is reported as quote / total_usd.

Two further checks need no router:
  - every Aquarius constant-product or stable pool Orbit credits is recomputed from the
    reserves, fee and amplification Aquarius's public API reports
    (GET https://amm-api.aqua.network/pools/<contract>/), for the amount Orbit sells into it;
  - exit paid in XLM, which Orbit values at the XLM/USDC mid, is quoted XLM -> USDC on
    Stellar Broker, to show what converting it would cost.

How to read the result: a router finds one best route over the venues it knows; Orbit sums
per-venue exits over the venues it reads. A router that does worse may simply not see a pool
Orbit reads; a router that does better may use venues Orbit does not count. Neither is proof
on its own, and the report says which venues Orbit used.

Contract-only tokens (no classic issuer) cannot be quoted by Horizon, and Stellar Broker's
public quote endpoint only accepts CODE-ISSUER assets; they are marked "not quotable".

Read-only: HTTP GETs only, sequential, with a delay between requests, timeouts and retries
on 429 / 5xx. Python 3 standard library only; safe under `python3 -I`.

Usage:
    python3 -I scripts/validate-depth.py                     # markdown report to stdout
    python3 -I scripts/validate-depth.py --json out.json     # also write raw results
    python3 -I scripts/validate-depth.py --latest latest.json --bands 200,1000,2500
"""

import argparse
import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from decimal import Decimal, ROUND_DOWN

LATEST_URL = "https://fahad-dezloper.github.io/Orbit/v1/latest.json"
BROKER_URL = "https://api.stellar.broker/quote"
HORIZON_URL = "https://horizon.stellar.org"
AQUARIUS_API = "https://amm-api.aqua.network"
USDC_CODE = "USDC"
USDC_ISSUER = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN"
USER_AGENT = "orbit-validate-depth/1.0"


class Http:
    def __init__(self, delay, timeout, retries):
        self.delay = delay
        self.timeout = timeout
        self.retries = retries
        self.last = 0.0

    def get_json(self, url):
        """GET a JSON document. Returns (status, body) where body is parsed JSON or text."""
        attempt = 0
        while True:
            wait = self.delay - (time.monotonic() - self.last)
            if wait > 0:
                time.sleep(wait)
            self.last = time.monotonic()
            req = urllib.request.Request(
                url, headers={"User-Agent": USER_AGENT, "Accept": "application/json"}
            )
            try:
                with urllib.request.urlopen(req, timeout=self.timeout) as r:
                    return r.status, json.loads(r.read().decode("utf-8"))
            except urllib.error.HTTPError as e:
                raw = e.read().decode("utf-8", "replace")
                if (e.code == 429 or e.code >= 500) and attempt < self.retries:
                    attempt += 1
                    retry_after = e.headers.get("Retry-After")
                    pause = float(retry_after) if retry_after and retry_after.isdigit() else 2.0 * 2**attempt
                    time.sleep(min(pause, 60.0))
                    continue
                try:
                    return e.code, json.loads(raw)
                except ValueError:
                    return e.code, raw[:300]
            except (urllib.error.URLError, TimeoutError, OSError) as e:
                if attempt < self.retries:
                    attempt += 1
                    time.sleep(2.0 * 2**attempt)
                    continue
                return None, str(e)


def amount_str(x):
    """A Stellar amount: at most 7 decimals, rounded down."""
    return str(x.quantize(Decimal("0.0000001"), rounding=ROUND_DOWN).normalize())


def is_classic(issuer):
    return issuer.startswith("G") and len(issuer) == 56


def broker_quote(http, code, issuer, amount, band_frac):
    q = urllib.parse.urlencode(
        {
            "sellingAsset": f"{code}-{issuer}",
            "buyingAsset": f"{USDC_CODE}-{USDC_ISSUER}",
            "sellingAmount": amount_str(amount),
            "slippageTolerance": str(band_frac),
        }
    )
    status, body = http.get_json(f"{BROKER_URL}?{q}")
    if status == 200 and isinstance(body, dict) and body.get("status") == "success":
        out = {"usdc": Decimal(body["estimatedBuyingAmount"])}
        direct = body.get("directTrade") or {}
        if direct.get("buying") is not None:
            out["direct_usdc"] = Decimal(direct["buying"])
        return out
    err = body.get("error") if isinstance(body, dict) else body
    return {"error": f"HTTP {status}: {err}"}


def broker_quote_xlm(http, amount):
    q = urllib.parse.urlencode(
        {
            "sellingAsset": "XLM",
            "buyingAsset": f"{USDC_CODE}-{USDC_ISSUER}",
            "sellingAmount": amount_str(amount),
        }
    )
    status, body = http.get_json(f"{BROKER_URL}?{q}")
    if status == 200 and isinstance(body, dict) and body.get("status") == "success":
        return {"usdc": Decimal(body["estimatedBuyingAmount"])}
    err = body.get("error") if isinstance(body, dict) else body
    return {"error": f"HTTP {status}: {err}"}


def horizon_quote(http, code, issuer, amount):
    q = urllib.parse.urlencode(
        {
            "source_asset_type": "credit_alphanum4" if len(code) <= 4 else "credit_alphanum12",
            "source_asset_code": code,
            "source_asset_issuer": issuer,
            "source_amount": amount_str(amount),
            "destination_assets": f"{USDC_CODE}:{USDC_ISSUER}",
        }
    )
    status, body = http.get_json(f"{HORIZON_URL}/paths/strict-send?{q}")
    if status == 200 and isinstance(body, dict):
        recs = body.get("_embedded", {}).get("records", [])
        if not recs:
            return {"usdc": Decimal(0), "path": "no path"}
        best = max(recs, key=lambda r: Decimal(r["destination_amount"]))
        hops = [p.get("asset_code", "XLM") for p in best.get("path", [])]
        return {
            "usdc": Decimal(best["destination_amount"]),
            "path": "direct" if not hops else "via " + ">".join(hops),
        }
    err = body.get("detail") or body.get("title") if isinstance(body, dict) else body
    return {"error": f"HTTP {status}: {err}"}


def stable_out(x, y, dx, amp, fee):
    """Curve-style StableSwap, two coins: output of selling dx of x into the pool."""
    n = Decimal(2)
    ann = Decimal(amp) * n
    s = x + y
    d = s
    for _ in range(255):
        dp = d * d / (x * n) * d / (y * n)
        prev = d
        d = (ann * s + dp * n) * d / ((ann - 1) * d + (n + 1) * dp)
        if abs(d - prev) <= Decimal("1e-12"):
            break
    x2 = x + dx
    c = d * d / (x2 * n) * d / (ann * n)
    b = x2 + d / ann
    y2 = d
    for _ in range(255):
        prev = y2
        y2 = (y2 * y2 + c) / (2 * y2 + b - d)
        if abs(y2 - prev) <= Decimal("1e-12"):
            break
    return (y - y2) * (1 - fee)


def aquarius_recompute(http, venue_exit, code):
    """Recompute one Aquarius pool's output for Orbit's base_sold from the pool reserves that
    Aquarius's own API reports. Constant-product and stable pools of classic assets only."""
    pool = venue_exit["venue"]["pool"]
    status, p = http.get_json(f"{AQUARIUS_API}/pools/{pool}/")
    if status != 200 or not isinstance(p, dict):
        return {"error": f"HTTP {status}"}
    toks = p.get("tokens_str", [])
    if any(":" not in t and t != "native" for t in toks):
        return {"error": "contract token, decimals not known here"}
    kind = p.get("pool_type")
    if kind not in ("constant_product", "stable"):
        return {"error": f"{kind} pool not recomputed"}
    counter = "native" if venue_exit["venue"]["counter"] == "XLM" else f"{USDC_CODE}:{USDC_ISSUER}"
    try:
        i_asset = next(i for i, t in enumerate(toks) if t.split(":")[0] == code)
        i_counter = toks.index(counter)
    except (StopIteration, ValueError):
        return {"error": "pool tokens do not match"}
    # Classic assets have 7 decimals; the API reports reserves in stroops with a ".0000000" tail.
    res = [Decimal(r) / Decimal(10_000_000) for r in p["reserves"]]
    x, y = res[i_asset], res[i_counter]
    fee = Decimal(p["fee"])
    dx = Decimal(venue_exit["quote"]["base_sold"])
    if kind == "constant_product":
        dxf = dx * (1 - fee)
        out = y * dxf / (x + dxf)
    else:
        out = stable_out(x, y, dx, p["a"], fee)
    orbit = Decimal(venue_exit["quote"]["counter_raised"])
    return {
        "pool": pool,
        "kind": kind,
        "base_sold": dx,
        "orbit_counter": orbit,
        "recomputed_counter": out,
        "ratio": out / orbit if orbit > 0 else None,
    }


def orbit_venues(depth):
    parts = []
    for v in depth["venues"]:
        usd = Decimal(v["usd"])
        if usd < 1:
            continue
        ven = v["venue"]
        if ven["kind"] == "sdex":
            name = f"SDEX/{ven['counter']}"
        else:
            name = f"{ven['protocol']}/{ven['counter']} {ven['pool'][:8]}"
        parts.append((usd, name))
    parts.sort(reverse=True)
    return [(name, usd) for usd, name in parts]


def evaluate(http, report, band):
    ref = Decimal(report["reference"]["price_usd"])
    depth = next(d for d in report["depths"] if d["band"] == band)
    exit_usd = Decimal(depth["total_usd"])
    base_sold = sum(Decimal(v["quote"]["base_sold"]) for v in depth["venues"])
    band_frac = Decimal(band) / Decimal(10_000)
    amount = exit_usd / ref
    row = {
        "code": report["code"],
        "issuer": report["issuer"],
        "band_bps": band,
        "reference_usd": ref,
        "orbit_exit_usd": exit_usd,
        "orbit_base_sold": base_sold,
        "amount": amount,
        "orbit_venues": orbit_venues(depth),
        "complete": report.get("complete", True),
        "routers": {},
        "pools": [],
    }
    # Independent recomputation of each Aquarius pool Orbit credits with at least $100.
    for v in depth["venues"]:
        ven = v["venue"]
        if ven["kind"] == "amm" and ven["protocol"] == "aquarius" and Decimal(v["usd"]) >= 100:
            rec = aquarius_recompute(http, v, report["code"])
            rec.setdefault("pool", ven["pool"])
            row["pools"].append(rec)
    # Exit paid in XLM is valued by Orbit at the XLM/USDC mid. What would that XLM fetch?
    xlm = sum(
        Decimal(v["quote"]["counter_raised"]) for v in depth["venues"] if v["venue"].get("counter") == "XLM"
    )
    xlm_usd_mid = sum(Decimal(v["usd"]) for v in depth["venues"] if v["venue"].get("counter") == "XLM")
    if xlm_usd_mid >= 1000:
        q = broker_quote_xlm(http, xlm)
        q["xlm"] = xlm
        q["orbit_usd"] = xlm_usd_mid
        if "usdc" in q:
            q["haircut"] = Decimal(1) - q["usdc"] / xlm_usd_mid
        row["xlm_leg"] = q
    if not is_classic(report["issuer"]):
        row["routers"] = {"broker": {"error": "not quotable"}, "horizon": {"error": "not quotable"}}
        return row
    value = amount * ref
    for name in ("broker", "horizon"):
        res = {}
        for label, amt in (("at_amount", amount), ("at_base_sold", base_sold)):
            if name == "broker":
                q = broker_quote(http, report["code"], report["issuer"], amt, band_frac)
            else:
                q = horizon_quote(http, report["code"], report["issuer"], amt)
            res[label] = q
        a = res["at_amount"]
        if "usdc" in a:
            drop = Decimal(1) - a["usdc"] / value if value > 0 else Decimal(0)
            a["drop"] = drop
            a["verdict"] = "better" if drop <= band_frac else "worse"
        b = res["at_base_sold"]
        if "usdc" in b and exit_usd > 0:
            b["vs_orbit"] = b["usdc"] / exit_usd
        row["routers"][name] = res
    return row


def pct(x, nd=2):
    return f"{(x * 100):.{nd}f}%"


def usd(x):
    return f"${x:,.0f}"


def render(rows, latest, bands):
    out = []
    measured = time.strftime("%Y-%m-%d %H:%M UTC", time.gmtime(latest["measured_at"]))
    out.append(f"Orbit run measured at {measured} ({latest.get('venues', '')}).")
    out.append(f"Quotes taken at {time.strftime('%Y-%m-%d %H:%M UTC', time.gmtime())}.")
    out.append("")
    out.append(
        "Drop = 1 - quote / (amount x reference). `better` means the router sold the amount "
        "within the band; `worse` means it did not."
    )
    out.append("")
    out.append(
        "| Asset | Band | Reference | Orbit exit | Amount sold | Broker USDC | Broker drop | "
        "Horizon USDC | Horizon drop | Horizon route |"
    )
    out.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |")
    for r in rows:
        cells = [
            r["code"],
            pct(Decimal(r["band_bps"]) / 10_000, 0),
            f"{r['reference_usd']:.7f}".rstrip("0").rstrip("."),
            usd(r["orbit_exit_usd"]),
            f"{r['amount']:,.2f}",
        ]
        for name in ("broker", "horizon"):
            a = r["routers"][name].get("at_amount", r["routers"][name])
            if "usdc" in a:
                cells += [usd(a["usdc"]), f"{pct(a['drop'])} {a['verdict']}"]
            else:
                cells += [a.get("error", "error"), ""]
        h = r["routers"]["horizon"].get("at_amount", {})
        cells.append(h.get("path", ""))
        out.append("| " + " | ".join(cells) + " |")
    out.append("")
    out.append(
        "Orbit's own claim, tested directly: sell the total `base_sold` across Orbit's venues; "
        "Orbit says it raises the exit. Ratio = router quote / Orbit exit (1.00 = matches)."
    )
    out.append("")
    out.append(
        "| Asset | Band | Orbit base sold | Orbit exit | Broker | Broker SDEX-only | Horizon | "
        "Orbit venues (USD) |"
    )
    out.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |")
    for r in rows:
        cells = [
            r["code"] + ("" if r["complete"] else " (run incomplete)"),
            pct(Decimal(r["band_bps"]) / 10_000, 0),
            f"{r['orbit_base_sold']:,.2f}",
            usd(r["orbit_exit_usd"]),
        ]
        bb = r["routers"]["broker"].get("at_base_sold")
        hb = r["routers"]["horizon"].get("at_base_sold")
        if bb is None:
            cells += ["not quotable", "", "not quotable"]
        else:
            cells.append(f"{usd(bb['usdc'])} ({bb['vs_orbit']:.2f})" if "usdc" in bb else bb["error"])
            cells.append(usd(bb["direct_usdc"]) if "direct_usdc" in bb else "")
            cells.append(f"{usd(hb['usdc'])} ({hb['vs_orbit']:.2f})" if "usdc" in hb else hb["error"])
        cells.append(", ".join(f"{n} {usd(v)}" for n, v in r["orbit_venues"]))
        out.append("| " + " | ".join(cells) + " |")
    out.append("")
    out.append(
        "Per-pool recomputation: each Aquarius pool Orbit credits, recomputed from the reserves, "
        "fee and amplification that Aquarius's own API reports, for the same amount Orbit sells "
        "into it. Ratio = recomputed / Orbit (Orbit reads the pool on-chain; 1.00 = agree)."
    )
    out.append("")
    out.append("| Asset | Band | Pool | Type | Sold into pool | Orbit output | Recomputed | Ratio |")
    out.append("| --- | ---: | --- | --- | ---: | ---: | ---: | ---: |")
    for r in rows:
        for p in r["pools"]:
            band = pct(Decimal(r["band_bps"]) / 10_000, 0)
            if "error" in p:
                out.append(f"| {r['code']} | {band} | {p['pool'][:8]} | {p['error']} | | | | |")
                continue
            out.append(
                f"| {r['code']} | {band} | {p['pool'][:8]} | {p['kind']} | {p['base_sold']:,.4f} | "
                f"{p['orbit_counter']:,.2f} | {p['recomputed_counter']:,.2f} | {p['ratio']:.4f} |"
            )
    out.append("")
    out.append(
        "XLM legs: Orbit values exit paid in XLM at the XLM/USDC mid. This is what Stellar Broker "
        "says that XLM would fetch in USDC (haircut = 1 - quote / Orbit's USD for those legs)."
    )
    out.append("")
    out.append("| Asset | Band | XLM raised | Orbit USD (at mid) | Broker USDC | Haircut |")
    out.append("| --- | ---: | ---: | ---: | ---: | ---: |")
    for r in rows:
        q = r.get("xlm_leg")
        if not q:
            continue
        band = pct(Decimal(r["band_bps"]) / 10_000, 0)
        if "usdc" in q:
            out.append(
                f"| {r['code']} | {band} | {q['xlm']:,.0f} | {usd(q['orbit_usd'])} | "
                f"{usd(q['usdc'])} | {pct(q['haircut'])} |"
            )
        else:
            out.append(f"| {r['code']} | {band} | {q['xlm']:,.0f} | {usd(q['orbit_usd'])} | {q['error']} | |")
    return "\n".join(out) + "\n"


def to_jsonable(x):
    if isinstance(x, Decimal):
        return str(x)
    if isinstance(x, dict):
        return {k: to_jsonable(v) for k, v in x.items()}
    if isinstance(x, (list, tuple)):
        return [to_jsonable(v) for v in x]
    return x


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--latest", default=LATEST_URL, help="Orbit latest.json URL or local file")
    ap.add_argument("--bands", default="200,1000", help="bands in bps, comma separated")
    ap.add_argument("--assets", default="", help="only these codes, comma separated")
    ap.add_argument("--delay", type=float, default=1.0, help="seconds between requests")
    ap.add_argument("--timeout", type=float, default=30.0)
    ap.add_argument("--retries", type=int, default=4)
    ap.add_argument("--json", help="also write raw results to this file")
    args = ap.parse_args()

    http = Http(args.delay, args.timeout, args.retries)
    if args.latest.startswith("http"):
        status, latest = http.get_json(args.latest)
        if status != 200 or not isinstance(latest, dict):
            sys.exit(f"could not read {args.latest}: {status} {latest}")
    else:
        with open(args.latest, encoding="utf-8") as f:
            latest = json.load(f)
    bands = [int(b) for b in args.bands.split(",") if b]
    only = {a for a in args.assets.split(",") if a}

    rows = []
    for rep in latest["reports"]:
        if only and rep["code"] not in only:
            continue
        if not rep.get("reference"):
            continue
        for band in bands:
            depth = next((d for d in rep["depths"] if d["band"] == band), None)
            if depth is None or Decimal(depth["total_usd"]) <= 0:
                continue
            print(f"quoting {rep['code']} at {band} bps", file=sys.stderr)
            rows.append(evaluate(http, rep, band))

    sys.stdout.write(render(rows, latest, bands))
    if args.json:
        with open(args.json, "w", encoding="utf-8") as f:
            json.dump(
                {"measured_at": latest["measured_at"], "quoted_at": int(time.time()), "rows": to_jsonable(rows)},
                f,
                indent=1,
            )


if __name__ == "__main__":
    main()
