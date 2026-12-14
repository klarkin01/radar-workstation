//! METAR / SPECI decoder (ADR-0035 §3, FR-SO-2): only the
//! groups a station plot and its readout need. Pure, token by token, and
//! **never panics**: a token it does not recognise is skipped and counted.
//! The only failure is a line without a station id and a `DDHHMMZ` time —
//! without those a report cannot be placed or time-matched at all.
//!
//! Units are stored SI and knots (temperatures °C, pressures hPa); the
//! temperature unit is a display decision (`obs.temperature_unit`), not a
//! decoding one.

use std::sync::Arc;

use super::StationId;

/// ADR-0035 §8: a longer line is not a METAR.
pub const MAX_LINE_BYTES: usize = 512;
/// ADR-0035 §8: tokens past this many are skipped and counted.
pub const MAX_TOKENS: usize = 64;
const MAX_WEATHER: usize = 3;
const MAX_WEATHER_BYTES: usize = 9;
const MAX_SKY_LAYERS: usize = 6;
/// ADR-0035 §3: a report time may be up to this far after the wall clock (skew).
pub const CLOCK_SKEW_SECS: i64 = 600;

const KT_PER_MPS: f32 = 1.943_844;
const KT_PER_KMH: f32 = 0.539_957;
const SM_PER_M: f32 = 1.0 / 1609.344;
const HPA_PER_INHG: f32 = 33.863_89;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportKind {
    Metar,
    Speci,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wind {
    /// Degrees true the wind blows *from*; `None` = variable (`VRB`).
    pub dir_deg: Option<u16>,
    pub speed_kt: u16,
    pub gust_kt: Option<u16>,
}

impl Wind {
    pub fn is_calm(&self) -> bool {
        self.speed_kt == 0
    }
}

/// Ordered by coverage, so the "most covered layer" is a `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkyCover {
    /// CLR, SKC, NSC, NCD, CAVOK.
    Clear,
    Few,
    Scattered,
    Broken,
    Overcast,
    /// VV: sky obscured.
    Obscured,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkyLayer {
    pub cover: SkyCover,
    /// Hundreds of feet; `None` when reported as `///` or for CLR-type groups.
    pub base_hft: Option<u16>,
}

/// One decoded report. `raw` keeps the original line for the cursor
/// readout (ADR-0035 §7), where the remarks and the `$` flag reach the operator.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub station: StationId,
    pub kind: ReportKind,
    pub obs_unix: i64,
    pub auto: bool,
    pub cor: bool,
    /// `NIL`: the station sent a report with no content. Draws nothing.
    pub nil: bool,
    /// `$`: the station's maintenance flag.
    pub maintenance: bool,
    pub wind: Option<Wind>,
    pub vis_sm: Option<f32>,
    /// Up to 3 present-weather codes as text (`+TSRA`, `-SN`, `VCSH`).
    pub weather: Vec<String>,
    pub sky: Vec<SkyLayer>,
    pub temp_c: Option<f32>,
    pub dew_c: Option<f32>,
    pub altim_hpa: Option<f32>,
    pub slp_hpa: Option<f32>,
    /// Tokens not recognised (or past [`MAX_TOKENS`]), skipped.
    pub skipped_tokens: u16,
    pub raw: Arc<str>,
}

impl Report {
    /// The most-covered layer, or `None` when the report carries no sky group.
    pub fn total_cover(&self) -> Option<SkyCover> {
        self.sky.iter().map(|l| l.cover).max()
    }
}

/// Why a line could not be decoded at all (ADR-0035 §3's minimum).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undecodable {
    Empty,
    TooLong,
    NoStation,
    NoTime,
}

impl std::fmt::Display for Undecodable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty line",
            Self::TooLong => "line longer than 512 bytes",
            Self::NoStation => "no station id",
            Self::NoTime => "no DDHHMMZ time",
        })
    }
}

/// Decode one report line against the wall clock `now_unix` (which resolves
/// the month and year `DDHHMMZ` leaves out).
pub fn decode(line: &str, now_unix: i64) -> Result<Report, Undecodable> {
    if line.len() > MAX_LINE_BYTES {
        return Err(Undecodable::TooLong);
    }
    let line = line.trim();
    let tokens = line.split_ascii_whitespace();
    if line.is_empty() {
        return Err(Undecodable::Empty);
    }

    let tokens: Vec<&str> = tokens.collect();
    let mut i = 0;
    let mut kind = ReportKind::Metar;
    let mut cor = false;
    // Leading type and correction markers, in either order.
    while let Some(&t) = tokens.get(i) {
        match t {
            "METAR" => kind = ReportKind::Metar,
            "SPECI" => kind = ReportKind::Speci,
            "COR" => cor = true,
            _ => break,
        }
        i += 1;
    }
    let station = tokens.get(i).and_then(|t| StationId::parse(t)).ok_or(Undecodable::NoStation)?;
    let obs_unix = tokens.get(i + 1).and_then(|t| resolve_time(t, now_unix)).ok_or(Undecodable::NoTime)?;
    i += 2;

    let mut r = Report {
        station,
        kind,
        obs_unix,
        auto: false,
        cor,
        nil: false,
        maintenance: false,
        wind: None,
        vis_sm: None,
        weather: Vec::new(),
        sky: Vec::new(),
        temp_c: None,
        dew_c: None,
        altim_hpa: None,
        slp_hpa: None,
        skipped_tokens: 0,
        raw: Arc::from(line),
    };

    #[derive(PartialEq)]
    enum Section {
        Body,
        /// After a trend marker (BECMG, TEMPO, NOSIG): forecast groups that
        /// must not overwrite the observation.
        Trend,
        Remarks,
    }
    let mut section = Section::Body;
    let skip = |r: &mut Report, n: usize| r.skipped_tokens = r.skipped_tokens.saturating_add(n.min(u16::MAX as usize) as u16);
    if tokens.len() > MAX_TOKENS {
        skip(&mut r, tokens.len() - MAX_TOKENS);
    }
    let tokens = &tokens[..tokens.len().min(MAX_TOKENS)];

    while let Some(&token) = tokens.get(i) {
        i += 1;
        if token == "$" {
            r.maintenance = true;
            continue;
        }
        let recognised = match section {
            Section::Remarks => remark(&mut r, token),
            Section::Trend => {
                if token == "RMK" {
                    section = Section::Remarks;
                }
                token == "RMK"
            }
            Section::Body => match token {
                "RMK" => {
                    section = Section::Remarks;
                    true
                }
                "BECMG" | "TEMPO" | "NOSIG" => {
                    section = Section::Trend;
                    true
                }
                "AUTO" => {
                    r.auto = true;
                    true
                }
                "COR" => {
                    r.cor = true;
                    true
                }
                "NIL" => {
                    r.nil = true;
                    true
                }
                "CAVOK" => {
                    r.vis_sm = Some(10_000.0 * SM_PER_M);
                    push_sky(&mut r, SkyLayer { cover: SkyCover::Clear, base_hft: None });
                    true
                }
                _ => body_group(&mut r, token, tokens.get(i).copied(), &mut i),
            },
        };
        if !recognised {
            skip(&mut r, 1);
        }
    }
    if r.nil {
        // A NIL report has no fields, whatever else the line carried.
        r = Report { wind: None, vis_sm: None, weather: Vec::new(), sky: Vec::new(), temp_c: None, dew_c: None, altim_hpa: None, slp_hpa: None, ..r };
    }
    Ok(r)
}

/// One body token (or two: `1 1/2SM`, advancing `i` past the second).
/// Returns whether it was recognised.
fn body_group(r: &mut Report, token: &str, next: Option<&str>, i: &mut usize) -> bool {
    if let Some(w) = wind(token) {
        r.wind.get_or_insert(w);
    } else if is_variable_direction(token) || is_rvr(token) {
    } else if let Some(v) = visibility_sm(token, None) {
        r.vis_sm = Some(v);
    } else if let Some(v) = is_whole_number(token).then(|| next.and_then(|n| visibility_sm(n, token.parse().ok()))).flatten() {
        r.vis_sm = Some(v);
        *i += 1;
    } else if let Some(v) = visibility_metres(token) {
        r.vis_sm.get_or_insert(v);
    } else if let Some(layer) = sky(token) {
        push_sky(r, layer);
    } else if let Some((t, d)) = temp_dew(token) {
        r.temp_c = Some(t);
        r.dew_c = d;
    } else if let Some(p) = altimeter_hpa(token) {
        r.altim_hpa.get_or_insert(p);
    } else if is_weather(token) {
        if r.weather.len() < MAX_WEATHER {
            r.weather.push(token.to_string());
        }
    } else {
        return false;
    }
    true
}

fn push_sky(r: &mut Report, layer: SkyLayer) {
    if r.sky.len() < MAX_SKY_LAYERS {
        r.sky.push(layer);
    }
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_whole_number(s: &str) -> bool {
    (1..=2).contains(&s.len()) && all_digits(s)
}

/// `DDHHMMZ` → the latest instant with that day, hour and minute that is
/// no later than `now + CLOCK_SKEW_SECS`, searching the current month and
/// the two before it (so a day 31 in a 30-day month resolves backwards,
/// never forwards) and the next one (skew across a month boundary).
pub fn resolve_time(token: &str, now_unix: i64) -> Option<i64> {
    let digits = token.strip_suffix('Z')?;
    if digits.len() != 6 || !all_digits(digits) {
        return None;
    }
    let n = |i: usize| digits[i..i + 2].parse::<u32>().ok();
    let (day, hour, minute) = (n(0)?, n(2)?, n(4)?);
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    let (year, month, ..) = crate::time::utc_from_unix(now_unix);
    let limit = now_unix.saturating_add(CLOCK_SKEW_SECS);
    (-2i32..=1)
        .filter_map(|delta| {
            let m0 = month as i32 - 1 + delta;
            let (y, m) = (year + m0.div_euclid(12), (m0.rem_euclid(12) + 1) as u32);
            let t = crate::time::unix_secs_from_civil((y, m, day, hour, minute, 0));
            // A day this month does not have rolls into the next month:
            // reject it rather than accept the rolled date.
            let (ry, rm, rd, ..) = crate::time::utc_from_unix(t);
            ((ry, rm, rd) == (y, m, day) && t <= limit).then_some(t)
        })
        .max()
}

/// `27015G25KT`, `VRB03KT`, `00000KT`, `27008MPS`, `090105KMH`.
fn wind(t: &str) -> Option<Wind> {
    let (body, factor) = if let Some(b) = t.strip_suffix("KT") {
        (b, 1.0)
    } else if let Some(b) = t.strip_suffix("MPS") {
        (b, KT_PER_MPS)
    } else if let Some(b) = t.strip_suffix("KMH") {
        (b, KT_PER_KMH)
    } else {
        return None;
    };
    if body.len() < 5 || !body.is_char_boundary(3) {
        return None;
    }
    let (dir, rest) = body.split_at(3);
    let dir_deg = match dir {
        "VRB" => None,
        d if all_digits(d) => match d.parse::<u16>().ok()? {
            v @ 0..=360 => Some(v % 360),
            _ => return None,
        },
        _ => return None,
    };
    let (speed, gust) = match rest.split_once('G') {
        Some((s, g)) => (s, Some(g)),
        None => (rest, None),
    };
    let to_kt = |s: &str| -> Option<u16> {
        if !(2..=3).contains(&s.len()) || !all_digits(s) {
            return None;
        }
        let v = s.parse::<f32>().ok()? * factor;
        Some(v.round().min(999.0) as u16)
    };
    let speed_kt = to_kt(speed)?;
    let gust_kt = match gust {
        Some(g) => Some(to_kt(g)?),
        None => None,
    };
    Some(Wind { dir_deg: if speed_kt == 0 { None } else { dir_deg }, speed_kt, gust_kt })
}

/// `250V310`: the variable-direction range. Recognised, not stored.
fn is_variable_direction(t: &str) -> bool {
    t.len() == 7 && t.as_bytes()[3] == b'V' && all_digits(&t[..3]) && all_digits(&t[4..])
}

/// `R28L/2400FT`, `R06/P6000FT`: runway visual range. Recognised, not stored.
fn is_rvr(t: &str) -> bool {
    t.len() >= 5 && t.starts_with('R') && t.as_bytes()[1].is_ascii_digit() && t.contains('/')
}

/// `10SM`, `1/2SM`, `M1/4SM`, `P6SM`, and the fraction half of `1 1/2SM`.
fn visibility_sm(t: &str, whole: Option<f32>) -> Option<f32> {
    let body = t.strip_suffix("SM")?;
    let body = body.strip_prefix('M').or_else(|| body.strip_prefix('P')).unwrap_or(body);
    let value = match body.split_once('/') {
        Some((n, d)) if all_digits(n) && all_digits(d) && n.len() <= 2 && d.len() <= 2 => {
            let d: f32 = d.parse().ok()?;
            if d == 0.0 {
                return None;
            }
            n.parse::<f32>().ok()? / d
        }
        Some(_) => return None,
        None if all_digits(body) && body.len() <= 3 => body.parse().ok()?,
        None => return None,
    };
    Some(whole.unwrap_or(0.0) + value)
}

/// `9999`, `0800`: metres (international form). `9999` means ≥ 10 km.
fn visibility_metres(t: &str) -> Option<f32> {
    (t.len() == 4 && all_digits(t)).then(|| {
        let m: f32 = t.parse().unwrap_or(0.0);
        if m >= 9999.0 { 10_000.0 * SM_PER_M } else { m * SM_PER_M }
    })
}

/// `FEW035`, `BKN012CB`, `OVC///`, `VV002`, `CLR`, `SKC`, `NSC`, `NCD`.
fn sky(t: &str) -> Option<SkyLayer> {
    let clear = SkyLayer { cover: SkyCover::Clear, base_hft: None };
    match t {
        "CLR" | "SKC" | "NSC" | "NCD" => return Some(clear),
        _ => {}
    }
    let (cover, rest) = if let Some(r) = t.strip_prefix("VV") {
        (SkyCover::Obscured, r)
    } else {
        if t.len() < 6 || !t.is_char_boundary(3) {
            return None;
        }
        let cover = match &t[..3] {
            "FEW" => SkyCover::Few,
            "SCT" => SkyCover::Scattered,
            "BKN" => SkyCover::Broken,
            "OVC" => SkyCover::Overcast,
            _ => return None,
        };
        (cover, &t[3..])
    };
    if rest.len() < 3 || !rest.is_char_boundary(3) {
        return None;
    }
    let (height, suffix) = rest.split_at(3);
    let base_hft = match height {
        "///" => None,
        h if all_digits(h) => h.parse().ok(),
        _ => return None,
    };
    if !matches!(suffix, "" | "CB" | "TCU" | "///") || (cover == SkyCover::Obscured && !suffix.is_empty()) {
        return None;
    }
    Some(SkyLayer { cover, base_hft })
}

/// `M05` → −5.
fn signed_whole(s: &str) -> Option<f32> {
    let (neg, digits) = match s.strip_prefix('M') {
        Some(d) => (true, d),
        None => (false, s),
    };
    if digits.len() != 2 || !all_digits(digits) {
        return None;
    }
    let v: f32 = digits.parse().ok()?;
    Some(if neg { -v } else { v })
}

/// `23/18`, `M05/M07`, `M05/`, `05/XX` (the dewpoint missing).
fn temp_dew(t: &str) -> Option<(f32, Option<f32>)> {
    let (a, b) = t.split_once('/')?;
    let temp = signed_whole(a)?;
    let dew = match b {
        "" | "//" | "XX" => None,
        b => Some(signed_whole(b)?),
    };
    Some((temp, dew))
}

/// `A2992` (inHg × 100) or `Q1013` (hPa).
fn altimeter_hpa(t: &str) -> Option<f32> {
    let (unit, digits) = t.split_at_checked(1)?;
    if digits.len() != 4 || !all_digits(digits) {
        return None;
    }
    let v: f32 = digits.parse().ok()?;
    match unit {
        "A" => Some(v / 100.0 * HPA_PER_INHG),
        "Q" => Some(v),
        _ => None,
    }
}

const WX_DESCRIPTORS: [&str; 8] = ["MI", "PR", "BC", "DR", "BL", "SH", "TS", "FZ"];
const WX_PHENOMENA: [&str; 22] = [
    "DZ", "RA", "SN", "SG", "IC", "PL", "GR", "GS", "UP", "BR", "FG", "FU", "VA", "DU", "SA", "HZ", "PY", "PO", "SQ",
    "FC", "SS", "DS",
];

/// `+TSRA`, `-SN`, `FG`, `VCSH`, `BR`, `TS`: intensity or proximity, an
/// optional descriptor, then phenomena (a descriptor alone is allowed for
/// `TS`, `SH` and with `VC`).
fn is_weather(t: &str) -> bool {
    if t.is_empty() || t.len() > MAX_WEATHER_BYTES || !t.is_ascii() {
        return false;
    }
    let (vc, rest) = match t.strip_prefix("VC") {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').or_else(|| t.strip_prefix('-')).unwrap_or(t)),
    };
    let (descriptor, mut rest) = match WX_DESCRIPTORS.iter().find(|d| rest.starts_with(**d)) {
        Some(d) => (true, &rest[d.len()..]),
        None => (false, rest),
    };
    let mut phenomena = 0;
    while rest.len() >= 2 {
        if !WX_PHENOMENA.contains(&&rest[..2]) {
            return false;
        }
        rest = &rest[2..];
        phenomena += 1;
    }
    rest.is_empty() && (phenomena > 0 || (descriptor && (vc || t.ends_with("TS") || t.ends_with("SH"))))
}

/// One remarks token: `SLP132` and `T02330183` (temperature/dewpoint in
/// tenths, which override the main group). Everything else is skipped.
fn remark(r: &mut Report, t: &str) -> bool {
    if let Some(d) = t.strip_prefix("SLP") {
        if d.len() == 3 && all_digits(d) {
            let v: f32 = d.parse().unwrap_or(0.0) / 10.0;
            r.slp_hpa = Some(if v < 50.0 { 1000.0 + v } else { 900.0 + v });
            return true;
        }
        return d == "NO";
    }
    if let Some(d) = t.strip_prefix('T') {
        let tenths = |s: &str| -> Option<f32> {
            let (sign, digits) = s.split_at_checked(1)?;
            if digits.len() != 3 || !all_digits(digits) {
                return None;
            }
            let v: f32 = digits.parse::<f32>().ok()? / 10.0;
            match sign {
                "0" => Some(v),
                "1" => Some(-v),
                _ => None,
            }
        };
        match d.len() {
            8 => {
                if let (Some(t), Some(dw)) = (tenths(&d[..4]), tenths(&d[4..])) {
                    r.temp_c = Some(t);
                    r.dew_c = Some(dw);
                    return true;
                }
            }
            4 => {
                if let Some(t) = tenths(d) {
                    r.temp_c = Some(t);
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::unix_secs_from_civil;

    /// 2026-11-28 01:30Z — the corpus fetch time.
    const NOW: i64 = 1_795_829_400;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        unix_secs_from_civil((y, mo, d, h, mi, 0))
    }

    fn ok(line: &str) -> Report {
        decode(line, NOW).unwrap_or_else(|e| panic!("{line:?}: {e}"))
    }

    #[test]
    fn now_is_what_the_tests_say_it_is() {
        assert_eq!(NOW, at(2026, 11, 28, 1, 30));
    }

    #[test]
    fn type_station_and_time() {
        let r = ok("METAR KDOV 280055Z AUTO 23011KT 10SM SCT075 08/02 A2959 RMK AO2 SLP024 T00830019");
        assert_eq!((r.kind, r.station.as_str(), r.obs_unix), (ReportKind::Metar, "KDOV", at(2026, 11, 28, 0, 55)));
        assert_eq!(ok("SPECI KWRI 280125Z AUTO 24014KT").kind, ReportKind::Speci);
        assert_eq!(ok("KWRI 280125Z 24014KT").kind, ReportKind::Metar, "no prefix is a METAR");
    }

    #[test]
    fn modifiers() {
        let r = ok("METAR COR KDOV 280055Z AUTO 23011KT");
        assert!(r.cor && r.auto && !r.nil);
        assert!(ok("METAR KDOV 280055Z COR 23011KT").cor);
        let nil = ok("METAR KDOV 280055Z NIL");
        assert!(nil.nil && nil.wind.is_none() && nil.sky.is_empty());
        assert!(ok("METAR KILG 280051Z AUTO 23009KT 10SM OVC050 08/02 A2958 RMK AO2 SLP018 T00830017 PNO $").maintenance);
    }

    #[test]
    fn wind_groups() {
        let w = |s: &str| ok(&format!("KDOV 280055Z {s}")).wind;
        assert_eq!(w("27015G25KT"), Some(Wind { dir_deg: Some(270), speed_kt: 15, gust_kt: Some(25) }));
        assert_eq!(w("VRB03KT"), Some(Wind { dir_deg: None, speed_kt: 3, gust_kt: None }));
        assert_eq!(w("00000KT"), Some(Wind { dir_deg: None, speed_kt: 0, gust_kt: None }));
        assert!(w("00000KT").unwrap().is_calm());
        assert_eq!(w("27008MPS"), Some(Wind { dir_deg: Some(270), speed_kt: 16, gust_kt: None }));
        assert_eq!(w("360105KT"), Some(Wind { dir_deg: Some(0), speed_kt: 105, gust_kt: None }));
        assert_eq!(w("27015KT 250V310"), Some(Wind { dir_deg: Some(270), speed_kt: 15, gust_kt: None }));
        assert_eq!(ok("KDOV 280055Z 27015KT 250V310").skipped_tokens, 0, "the variable range is recognised");
        assert_eq!(w("/////KT"), None);
        assert_eq!(w("99915KT"), None);
    }

    #[test]
    fn visibility_groups() {
        let v = |s: &str| ok(&format!("KDOV 280055Z {s}")).vis_sm;
        assert_eq!(v("10SM"), Some(10.0));
        assert_eq!(v("1 1/2SM"), Some(1.5));
        assert_eq!(v("M1/4SM"), Some(0.25));
        assert_eq!(v("P6SM"), Some(6.0));
        assert!((v("9999").unwrap() - 6.2137).abs() < 0.01);
        assert!((v("0800").unwrap() - 0.497).abs() < 0.01);
        assert!((v("CAVOK").unwrap() - 6.2137).abs() < 0.01);
        assert_eq!(ok("KDOV 280055Z 1 1/2SM").skipped_tokens, 0);
    }

    #[test]
    fn weather_groups() {
        let r = ok("KDOV 280055Z 1/2SM +TSRA BR VCSH FG");
        assert_eq!(r.weather, ["+TSRA", "BR", "VCSH"], "at most three");
        assert_eq!(ok("KDOV 280055Z -SN").weather, ["-SN"]);
        assert_eq!(ok("KDOV 280055Z TS").weather, ["TS"]);
        assert_eq!(ok("KDOV 280055Z FZRA").weather, ["FZRA"]);
        assert!(ok("KDOV 280055Z XXRA").weather.is_empty());
    }

    #[test]
    fn sky_groups_and_total_cover() {
        let r = ok("KDOV 280055Z FEW035 BKN012CB OVC080");
        assert_eq!(r.sky.len(), 3);
        assert_eq!(r.sky[1], SkyLayer { cover: SkyCover::Broken, base_hft: Some(12) });
        assert_eq!(r.total_cover(), Some(SkyCover::Overcast));
        assert_eq!(ok("KDOV 280055Z VV002").total_cover(), Some(SkyCover::Obscured));
        for clear in ["CLR", "SKC", "NSC", "NCD"] {
            assert_eq!(ok(&format!("KDOV 280055Z {clear}")).total_cover(), Some(SkyCover::Clear), "{clear}");
        }
        assert_eq!(ok("KDOV 280055Z SCT///").sky[0].base_hft, None);
        assert_eq!(ok("KDOV 280055Z 10SM").total_cover(), None, "no sky group is missing, not clear");
    }

    #[test]
    fn temperature_and_dewpoint() {
        let td = |s: &str| {
            let r = ok(&format!("KDOV 280055Z {s}"));
            (r.temp_c, r.dew_c)
        };
        assert_eq!(td("23/18"), (Some(23.0), Some(18.0)));
        assert_eq!(td("M05/M07"), (Some(-5.0), Some(-7.0)));
        assert_eq!(td("M05/"), (Some(-5.0), None));
    }

    #[test]
    fn pressure_groups() {
        assert!((ok("KDOV 280055Z A2992").altim_hpa.unwrap() - 1013.2).abs() < 0.1);
        assert_eq!(ok("KDOV 280055Z Q1013").altim_hpa, Some(1013.0));
    }

    #[test]
    fn remarks_sea_level_pressure_and_tenths_override() {
        let r = ok("METAR KDOV 280055Z 23011KT 08/02 A2959 RMK AO2 SLP024 T00830019");
        assert_eq!(r.slp_hpa, Some(1002.4));
        assert_eq!(r.temp_c, Some(8.3));
        assert_eq!(r.dew_c, Some(1.9));
        assert_eq!(ok("KDOV 280055Z RMK SLP982").slp_hpa, Some(998.2));
        let cold = ok("KDOV 280055Z M05/M07 RMK T10521072");
        assert_eq!((cold.temp_c, cold.dew_c), (Some(-5.2), Some(-7.2)));
    }

    #[test]
    fn everything_else_is_skipped_and_counted_never_fatal() {
        let r = ok("KDOV 280055Z 23011KT FOO R28L/2400FT 10SM BAR 08/02 RMK AO2 PNO");
        assert_eq!(r.wind.unwrap().speed_kt, 11);
        assert_eq!(r.vis_sm, Some(10.0));
        assert_eq!(r.skipped_tokens, 4, "FOO, BAR, AO2, PNO (RVR is recognised)");
    }

    #[test]
    fn trend_groups_never_overwrite_the_observation() {
        let r = ok("EGLL 280050Z 24010KT 9999 FEW030 08/04 Q1003 BECMG 30025KT 2000 OVC005");
        assert_eq!(r.wind.unwrap().speed_kt, 10);
        assert_eq!(r.total_cover(), Some(SkyCover::Few));
        assert_eq!(ok("EGLL 280050Z 24010KT NOSIG").wind.unwrap().speed_kt, 10);
    }

    #[test]
    fn the_undecodable_minimum() {
        assert_eq!(decode("", NOW), Err(Undecodable::Empty));
        assert_eq!(decode("   ", NOW), Err(Undecodable::Empty));
        assert_eq!(decode("METAR", NOW), Err(Undecodable::NoStation));
        assert_eq!(decode("METAR K! 280055Z", NOW), Err(Undecodable::NoStation));
        assert_eq!(decode("METAR KDOV", NOW), Err(Undecodable::NoTime));
        assert_eq!(decode("METAR KDOV 28005Z", NOW), Err(Undecodable::NoTime));
        assert_eq!(decode("METAR KDOV 322400Z", NOW), Err(Undecodable::NoTime));
        assert_eq!(decode(&format!("KDOV 280055Z {}", "X".repeat(MAX_LINE_BYTES)), NOW), Err(Undecodable::TooLong));
    }

    #[test]
    fn tokens_past_the_bound_are_skipped() {
        let line = format!("KDOV 280055Z {}", "TS ".repeat(100));
        let r = ok(&line);
        assert_eq!(r.weather.len(), MAX_WEATHER);
        assert_eq!(r.skipped_tokens as usize, 102 - MAX_TOKENS);
    }

    #[test]
    fn time_resolves_into_the_current_month() {
        assert_eq!(resolve_time("280055Z", NOW), Some(at(2026, 11, 28, 0, 55)));
        assert_eq!(resolve_time("272355Z", NOW), Some(at(2026, 11, 27, 23, 55)));
    }

    #[test]
    fn time_resolves_across_a_month_boundary() {
        let now = at(2026, 12, 1, 0, 30);
        assert_eq!(resolve_time("302355Z", now), Some(at(2026, 11, 30, 23, 55)));
        // November has no 31st: the latest 31st at or before now is October's.
        assert_eq!(resolve_time("312355Z", now), Some(at(2026, 10, 31, 23, 55)));
    }

    #[test]
    fn time_resolves_across_a_year_boundary() {
        let now = at(2027, 1, 1, 0, 5);
        assert_eq!(resolve_time("312350Z", now), Some(at(2026, 12, 31, 23, 50)));
    }

    #[test]
    fn time_resolves_on_29_february() {
        assert_eq!(resolve_time("292355Z", at(2028, 3, 1, 0, 5)), Some(at(2028, 2, 29, 23, 55)));
        // 2027 has no 29 February: the latest 29th before 1 March 2027 is January's.
        assert_eq!(resolve_time("292355Z", at(2027, 3, 1, 0, 5)), Some(at(2027, 1, 29, 23, 55)));
    }

    #[test]
    fn time_tolerates_ten_minutes_of_clock_skew_and_no_more() {
        let now = at(2026, 11, 30, 23, 55);
        assert_eq!(resolve_time("010004Z", now), Some(at(2026, 12, 1, 0, 4)), "4 min ahead, next month");
        assert_eq!(resolve_time("010006Z", now), Some(at(2026, 11, 1, 0, 6)), "11 min ahead is not skew: a month back");
        assert_eq!(resolve_time("302359Z", now), Some(at(2026, 11, 30, 23, 59)));
    }
}
