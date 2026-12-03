#!/usr/bin/env python3
"""Phase 0 measurement for design/surface-obs.md (§13.1). Dev-only, standard
library only, run with `python3 -I`. Never imported or run by the build.

    python3 -I crates/radar-workstation/tests/fixtures/metar/scan.py OUT_DIR

Reads the committed built-in station table (src/obs/stations.txt) and the
site table (src/sites_generated.rs), then against aviationweather.gov:

  1. per site: stations within 460 km; one `ids=` batch fetch per BATCH
     stations at hours=1 — status, Content-Encoding, Transfer-Encoding,
     bytes, report count, the raw line prefix, redirects;
  2. `%2C`-encoded commas accepted;
  3. a station with no reports (the 204 case);
  4. what a response at the 400-entry cap looks like;
  5. R: reports per station per 1 h and 3 h window over the archive's 30
     days, for the dense-site stations of highest rank.

Requests carry only the generic `User-Agent: radar-workstation/<ver>`, are
sent one at a time, and are paced well under AWC's 100/minute. Raw response
bodies are written to OUT_DIR (a fresh directory of its own) for corpus
selection; a JSON summary goes to stdout.
"""
from __future__ import annotations

import json
import math
import pathlib
import re
import sys
import time
import urllib.error
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[5]
STATIONS = ROOT / "crates/radar-workstation/src/obs/stations.txt"
SITES = ROOT / "crates/radar-workstation/src/sites_generated.rs"
HOST = "https://aviationweather.gov"
UA = "radar-workstation/0.1.0"
RANGE_KM = 460.0
CAP = 400
BATCH = 50
PACE_S = 1.5
SITES_MEASURED = ["KMSX", "KCBW", "KOKX", "KLOT", "KDOX", "KTLX", "KFWS"]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def get(path: str) -> dict:
    time.sleep(PACE_S)
    req = urllib.request.Request(HOST + path, headers={"User-Agent": UA})
    try:
        with OPENER.open(req, timeout=30) as r:
            body = r.read()
            return {"status": r.status, "headers": dict(r.headers), "body": body}
    except urllib.error.HTTPError as e:
        return {"status": e.code, "headers": dict(e.headers or {}), "body": e.read() if e.fp else b""}


def km(lat1, lon1, lat2, lon2):
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dl = math.radians(lon2 - lon1)
    c = math.acos(max(-1.0, min(1.0, math.sin(p1) * math.sin(p2) + math.cos(p1) * math.cos(p2) * math.cos(dl))))
    return c * 6371.0


def load_stations():
    out = []
    for line in STATIONS.read_text(encoding="utf-8").splitlines():
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        f = line.split(None, 4)
        out.append((f[0], float(f[1]), float(f[2]), int(f[3])))
    return out


def load_sites():
    pat = re.compile(r'id: "(\w+)".*?lat: ([-\d.]+), lon: ([-\d.]+)')
    return {m[1]: (float(m[2]), float(m[3])) for m in pat.finditer(SITES.read_text())}


def summarise(resp: dict) -> dict:
    lines = [l for l in resp["body"].decode("utf-8", "replace").splitlines() if l.strip()]
    h = {k.lower(): v for k, v in resp["headers"].items()}
    return {
        "status": resp["status"],
        "content_encoding": h.get("content-encoding"),
        "transfer_encoding": h.get("transfer-encoding"),
        "location": h.get("location"),
        "bytes": len(resp["body"]),
        "reports": len(lines),
        "prefixes": sorted({l.split()[0] for l in lines if l.split()}),
    }


def window_max(times: list[int], width: int) -> int:
    times = sorted(times)
    best, j = 0, 0
    for i, t in enumerate(times):
        while times[j] <= t - width:
            j += 1
        best = max(best, i - j + 1)
    return best


def obs_time(line: str, ref: time.struct_time) -> int | None:
    m = re.search(r"\b(\d{2})(\d{2})(\d{2})Z\b", line)
    if not m:
        return None
    d, hh, mm = map(int, m.groups())
    # Good enough for counting: day-of-month * 1440 + minute of day, with a
    # month wrap folded onto the reference month.
    return d * 1440 + hh * 60 + mm


def main() -> int:
    out_dir = pathlib.Path(sys.argv[1])
    out_dir.mkdir(parents=True, exist_ok=True)
    stations = load_stations()
    sites = load_sites()
    result = {"sites": {}, "probes": {}, "r": {}}

    for site in SITES_MEASURED:
        slat, slon = sites[site]
        near = sorted((km(slat, slon, la, lo), sid, rk) for sid, la, lo, rk in stations if km(slat, slon, la, lo) <= RANGE_KM)
        ids = [sid for _, sid, _ in near]
        batches = [ids[i : i + BATCH] for i in range(0, len(ids), BATCH)]
        rows = []
        for n, b in enumerate(batches):
            resp = get(f"/api/data/metar?ids={'%2C'.join(b)}&format=raw&hours=1")
            (out_dir / f"{site}-h1-{n}.txt").write_bytes(resp["body"])
            rows.append(summarise(resp))
        result["sites"][site] = {
            "stations_in_range": len(ids),
            "requests": len(batches),
            "bytes": sum(r["bytes"] for r in rows),
            "reports": sum(r["reports"] for r in rows),
            "statuses": sorted({r["status"] for r in rows}),
            "content_encoding": sorted({str(r["content_encoding"]) for r in rows}),
            "transfer_encoding": sorted({str(r["transfer_encoding"]) for r in rows}),
            "redirects": sum(1 for r in rows if 300 <= r["status"] < 400),
            "prefixes": sorted({p for r in rows for p in r["prefixes"]}),
            "max_reports_per_station_h1": 0,
        }
        per = {}
        for f in out_dir.glob(f"{site}-h1-*.txt"):
            for l in f.read_text("utf-8", "replace").splitlines():
                t = l.split()
                if len(t) >= 2:
                    per[t[1]] = per.get(t[1], 0) + 1
        result["sites"][site]["max_reports_per_station_h1"] = max(per.values(), default=0)
        result["sites"][site]["reporting"] = len(per)

    # Probes against the dense KDOX set.
    kdox = sorted(((km(*sites["KDOX"], la, lo), sid) for sid, la, lo, _ in stations), key=lambda x: x[0])
    kdox_ids = [sid for d, sid in kdox if d <= RANGE_KM]
    result["probes"]["comma_plain"] = summarise(get(f"/api/data/metar?ids={','.join(kdox_ids[:5])}&format=raw&hours=1"))
    result["probes"]["no_reports_station"] = summarise(get("/api/data/metar?ids=KZZZ&format=raw&hours=1"))
    cap = get(f"/api/data/metar?ids={'%2C'.join(kdox_ids[:150])}&format=raw&hours=6")
    (out_dir / "cap-probe.txt").write_bytes(cap["body"])
    result["probes"]["cap_150ids_h6"] = summarise(cap)
    result["probes"]["www_host"] = "not probed (AWC: use the bare host)"

    # R calibration: the highest-ranked stations around the dense and
    # plains sites, 30 days of archive (three 10-day requests per station: each
    # answers at most 400 entries).
    targets = []
    for site in ["KLOT", "KFWS", "KTLX", "KDOX", "KOKX"]:
        slat, slon = sites[site]
        ranked = sorted((rk, km(slat, slon, la, lo), sid) for sid, la, lo, rk in stations if km(slat, slon, la, lo) <= 150)
        targets += [sid for _, _, sid in ranked[:4]]
    now = time.gmtime()
    per_station = {}
    for sid in dict.fromkeys(targets):
        times = []
        for back_days in (0, 10, 20):
            end = time.gmtime(time.time() - back_days * 86400)
            date = time.strftime("%Y%m%d_%H%M", end)
            resp = get(f"/api/data/metar?ids={sid}&format=raw&hours=240&date={date}")
            (out_dir / f"r-{sid}-{back_days}.txt").write_bytes(resp["body"])
            for l in resp["body"].decode("utf-8", "replace").splitlines():
                t = obs_time(l, now)
                if t is not None:
                    times.append(t)
        times = sorted(set(times))
        per_station[sid] = {"n": len(times), "max_1h": window_max(times, 60), "max_3h": window_max(times, 180)}
    vals1 = sorted(v["max_1h"] for v in per_station.values())
    vals3 = sorted(v["max_3h"] for v in per_station.values())
    result["r"] = {
        "stations": per_station,
        "max_1h": max(vals1, default=0),
        "max_3h": max(vals3, default=0),
        "p99_1h": vals1[min(len(vals1) - 1, int(0.99 * len(vals1)))] if vals1 else 0,
    }
    json.dump(result, sys.stdout, indent=1, default=str)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
