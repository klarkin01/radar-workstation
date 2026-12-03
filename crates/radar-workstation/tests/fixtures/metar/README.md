# METAR corpus — captured 2026-11-28

The input corpus for `tests/obs_hardening.rs` and the evidence behind the Phase 0
numbers in [`design/surface-obs.md`](../../../../../design/surface-obs.md) §13.1 and
[ADR-0035](../../../../../docs/adr/0035-surface-observations.md).

## Contents

| File | What it is |
|---|---|
| `corpus.txt` | 330 real METAR/SPECI lines from `aviationweather.gov/api/data/metar?format=raw`: up to three lines for each D-7 group (COR, CAVOK, MPS, VV, `M` temperatures, fractional and metric visibility, `$`, weather codes, gusts, VRB, calm, `Q` pressure, variable direction, RVR, trend groups, SPECI…), then 250 seeded-random lines (seed `20261128`) |
| `synthetic.txt` | Two hand-written lines for D-7 rows that appeared in none of the 20,854 fetched reports: `NIL`, and `P6SM` |
| `manifest.json` | Source, retrieval date, licence, selection rule, line count and SHA-256 for each file |
| `scan.py` | The Phase 0 measurement script that produced the responses these lines were chosen from |

Licence: NOAA/NWS data, public domain (<https://www.weather.gov/disclaimer>).

## `scan.py`

Dev-only (`utility/README.md`'s rules apply): standard library only, run with
`python3 -I`, downloads into a directory of their own, and requests carry only the generic
`User-Agent: radar-workstation/<ver>` — nothing that identifies the developer. Requests
go one at a time, paced at 1.5 s.

```
mkdir -p /tmp/metar-scan
python3 -I crates/radar-workstation/tests/fixtures/metar/scan.py /tmp/metar-scan > scan.json
```

It reads the committed station table (`src/obs/stations.txt`) and site table, then
measures, per site, the stations within 460 km and one `hours=1` fetch per 50 of them
(status, `Content-Encoding`, `Transfer-Encoding`, bytes, report count, line prefixes,
redirects); probes plain and `%2C` commas, a station with no data (204), and a 150-id
`hours=6` request to see the 400-entry cap; and pulls 30 days of archive for the four
highest-ranked stations near five dense or plains sites to calibrate reports per station
per hour.

Regenerating the corpus is a judgement call, not a script: pick lines that cover the D-7
table, update `manifest.json`, and keep the golden assertions in `obs_hardening.rs` true.
