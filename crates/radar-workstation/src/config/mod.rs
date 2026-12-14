//! Configuration persistence (stage-2-make-the-application-exist.md S2-W4, FR-CP-1/2/3, ADR-0019). A
//! workspace-local `key = value` parser (stage-2-make-the-application-exist.md S2-f), not `toml` + `serde` — see
//! ADR-0019 for the reasoning: this project's answer to "an untrusted-input
//! parser on a must-not-crash path" has consistently been to own it and
//! fuzz it, same as `http-ingest` and `nexrad-decoder`.
//!
//! Loading a config **never returns an error**. [`load`] returns
//! `(Config, Vec<Event>)` — an unparseable line, a bad value, an unknown
//! site, or a missing/unreadable file are all reported as typed events and
//! produce a default, never a fatal error. FR-CP-3 ("must start
//! successfully with a missing or corrupt configuration file") is
//! therefore a property of this function's signature, not a code path
//! someone has to remember to test.

mod parse;
mod save;

use std::path::Path;
use std::time::Duration;

use crate::compute::DisplayProduct;
use crate::event::Event;
use crate::ingest::s3_poll;
use crate::sites::{self, Site};

pub use save::save;

/// FR-DA-2's configurable polling interval is clamped to this range.
/// Un-clamped, a small value would hammer a public S3 bucket.
pub const POLL_INTERVAL_MIN: Duration = Duration::from_secs(2);
pub const POLL_INTERVAL_MAX: Duration = Duration::from_secs(60);

const SITE_KEY: &str = "site";
const POLL_INTERVAL_KEY: &str = "ingest.poll_interval_seconds";
pub const WINDOW_WIDTH_KEY: &str = "window.width";
pub const WINDOW_HEIGHT_KEY: &str = "window.height";
pub const VIEW_PRODUCT_KEY: &str = "view.product";
/// FR-DR-3/FR-CP-1 (stage-5-map-underlays.md S5-f): layer 6 (primary roads) and the reference
/// geometry (range rings/spokes) toggles, persisted the same one-line way
/// `view.product` already is.
pub const VIEW_HIGHWAYS_KEY: &str = "view.highways";
pub const VIEW_REFERENCE_KEY: &str = "view.reference";

/// FR-DA-10 / ADR-0030. Read-only in the ADR-0019 sense: loaded, never
/// written back — like `ingest.poll_interval_seconds`, unlike `view.*`.
pub const HISTORY_FRAMES_KEY: &str = "history.frames";
pub const HISTORY_BUDGET_MB_KEY: &str = "history.budget_mb";
/// ADR-0033: launch backfill on or off. Read-only, like the other
/// `history.*` keys. `false` is for operators on metered or locked-down
/// links — it removes backfill's second connection to the bucket.
pub const HISTORY_BACKFILL_KEY: &str = "history.backfill";
/// Out-of-range values fall back to the default and report
/// `ConfigValueInvalid`, the same "reject, don't clamp" precedent the
/// window-geometry keys set (stage-4-first-pixels.md §10): the operator asked for a specific
/// memory commitment, and every value in range is not equally safe the way
/// a poll interval is.
pub const HISTORY_FRAMES_RANGE: std::ops::RangeInclusive<usize> = 1..=64;
pub const HISTORY_BUDGET_MB_RANGE: std::ops::RangeInclusive<usize> = 0..=4096;

/// FR-TL-5 / ADR-0031 (Stage 6a Part C). `timeline.loop_frames` is written
/// back on a clean shutdown (the `,` / `.` keys change it); the interval and
/// dwell are set-once preferences — read-only, like `history.*` — and have
/// no keys (Restraint). Out of range → default + `ConfigValueInvalid`.
pub const TIMELINE_LOOP_FRAMES_KEY: &str = "timeline.loop_frames";
pub const TIMELINE_FRAME_MS_KEY: &str = "timeline.frame_ms";
pub const TIMELINE_DWELL_MS_KEY: &str = "timeline.dwell_ms";
pub const TIMELINE_LOOP_FRAMES_RANGE: std::ops::RangeInclusive<usize> = 2..=64;
pub const TIMELINE_FRAME_MS_RANGE: std::ops::RangeInclusive<u64> = 50..=2000;
pub const TIMELINE_DWELL_MS_RANGE: std::ops::RangeInclusive<u64> = 0..=10_000;
pub const TIMELINE_LOOP_FRAMES_DEFAULT: usize = 12;
pub const TIMELINE_FRAME_MS_DEFAULT: u64 = 250;
pub const TIMELINE_DWELL_MS_DEFAULT: u64 = 1500;

/// Surface observations (ADR-0035 §2; every key is in QUICK-START.md).
/// `obs.enabled` is read-only and alone decides whether the obs task — and
/// its one connection to `aviationweather.gov` — exists (ADR-0035 §2, BC-1); it
/// defaults to `false`. `obs.temperature_unit` is read-only and only
/// formats text. `view.obs` (the `O` key) toggles display and is written
/// back like `view.highways`.
pub const OBS_ENABLED_KEY: &str = "obs.enabled";
pub const OBS_TEMPERATURE_UNIT_KEY: &str = "obs.temperature_unit";
pub const VIEW_OBS_KEY: &str = "view.obs";

/// `obs.temperature_unit`: the station plot's temperature and dewpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TemperatureUnit {
    /// The US operating convention, and the default.
    #[default]
    Fahrenheit,
    Celsius,
}

/// Window-geometry clamp bounds (stage-4-first-pixels.md S4-W7 §10). Out-of-range values fall back
/// to the built-in default and report `ConfigValueInvalid` rather than
/// being silently clamped — a saved geometry that doesn't fit the current
/// display is an operator-visible surprise worth flagging, unlike the poll
/// interval, which is clamped because any value in range is still safe.
pub const WINDOW_WIDTH_RANGE: std::ops::RangeInclusive<u32> = 640..=7680;
pub const WINDOW_HEIGHT_RANGE: std::ops::RangeInclusive<u32> = 480..=4320;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// `None` if the file had no `site` key, an unparseable one, or an
    /// unknown site ID — the caller (CLI site resolution, stage-2-make-the-application-exist.md §6.4) decides
    /// what to do about that; this module's job is only to say cleanly
    /// what the *file* said.
    pub site: Option<&'static Site>,
    pub poll_interval: Duration,
    /// `None` when the file carried no valid `window.width` — the render
    /// loop (stage-4-first-pixels.md S4-W1 §4.2) supplies its own 1280×800 default. Same for
    /// `window_height` and `view_product`. Persisted back only on a clean
    /// shutdown, and only when actually changed (stage-4-first-pixels.md §10).
    pub window_width: Option<u32>,
    pub window_height: Option<u32>,
    pub view_product: Option<DisplayProduct>,
    /// `None` when the file carried no valid `view.highways`/`view.reference`
    /// — the render loop supplies its own default (`true`, both — stage-5-map-underlays.md S5-f).
    pub show_highways: Option<bool>,
    pub show_reference: Option<bool>,
    /// `None` when the file carried no valid `history.frames`/
    /// `history.budget_mb` — `main` builds `state::RetentionPolicy::default()`
    /// from whichever of the two is absent (ADR-0030).
    pub history_frames: Option<usize>,
    pub history_budget_mb: Option<usize>,
    /// `None` when the file carried no valid `history.backfill` — `main`
    /// treats that as `true` (ADR-0033).
    pub history_backfill: Option<bool>,
    /// `None` when the file carried no valid `timeline.*` value — the
    /// render loop's `Timeline::from_config` applies the `TIMELINE_*_DEFAULT`.
    pub timeline_loop_frames: Option<usize>,
    pub timeline_frame_ms: Option<u64>,
    pub timeline_dwell_ms: Option<u64>,
    /// `None` when the file carried no valid `obs.enabled` — `main` treats
    /// that as `false`: no observation connection unless asked for (ADR-0035 §2).
    pub obs_enabled: Option<bool>,
    pub obs_temperature_unit: Option<TemperatureUnit>,
    /// `None` → the render loop's default (`true`).
    pub show_obs: Option<bool>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            site: None,
            poll_interval: s3_poll::DEFAULT_POLL_INTERVAL,
            window_width: None,
            window_height: None,
            view_product: None,
            show_highways: None,
            show_reference: None,
            history_frames: None,
            history_budget_mb: None,
            history_backfill: None,
            timeline_loop_frames: None,
            timeline_frame_ms: None,
            timeline_dwell_ms: None,
            obs_enabled: None,
            obs_temperature_unit: None,
            show_obs: None,
        }
    }
}

/// Loads configuration from `path`.
///
/// - Missing file: silent defaults — the expected first-run case, not an
///   error, and not reported.
/// - Any other read failure (permissions, not a regular file, etc.):
///   defaults, plus one `Event::ConfigUnreadable`.
/// - Malformed content (bad lines, bad values, an unknown site, an
///   out-of-range interval): the affected field falls back to its default,
///   and each problem is reported as its own typed [`Event`]. Every other
///   valid key still takes effect — one bad line does not throw away the
///   rest of the file.
pub fn load(path: &Path) -> (Config, Vec<Event>) {
    let mut events = Vec::new();

    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Config::default(), events),
        Err(e) => {
            events.push(Event::ConfigUnreadable { path: path.display().to_string(), reason: e.to_string() });
            return (Config::default(), events);
        }
    };

    let (pairs, skipped_lines) = parse::parse(&text);
    events.extend(skipped_lines.into_iter().map(|line| Event::ConfigLineUnparseable { line }));

    let mut config = Config::default();
    for (key, value) in pairs {
        apply_key(&mut config, &key, value, &mut events);
    }

    (config, events)
}

fn apply_key(config: &mut Config, key: &str, value: String, events: &mut Vec<Event>) {
    match key {
        SITE_KEY => match sites::by_id(&value) {
            Some(site) => config.site = Some(site),
            None => events.push(Event::ConfigUnknownSite { site: value }),
        },
        POLL_INTERVAL_KEY => match value.parse::<u64>() {
            Ok(secs) => {
                let requested = Duration::from_secs(secs);
                let clamped = requested.clamp(POLL_INTERVAL_MIN, POLL_INTERVAL_MAX);
                if clamped != requested {
                    events.push(Event::ConfigPollIntervalClamped { requested_secs: secs, clamped_secs: clamped.as_secs() });
                }
                config.poll_interval = clamped;
            }
            Err(_) => events.push(Event::ConfigValueInvalid { key: key.to_string(), value }),
        },
        WINDOW_WIDTH_KEY => {
            config.window_width = parse_dimension(key, &value, WINDOW_WIDTH_RANGE, events);
        }
        WINDOW_HEIGHT_KEY => {
            config.window_height = parse_dimension(key, &value, WINDOW_HEIGHT_RANGE, events);
        }
        VIEW_PRODUCT_KEY => match DisplayProduct::parse(&value) {
            Some(product) => config.view_product = Some(product),
            None => events.push(Event::ConfigValueInvalid { key: key.to_string(), value }),
        },
        VIEW_HIGHWAYS_KEY => config.show_highways = parse_bool(key, &value, events),
        VIEW_REFERENCE_KEY => config.show_reference = parse_bool(key, &value, events),
        HISTORY_FRAMES_KEY => {
            config.history_frames = parse_in_range(key, &value, HISTORY_FRAMES_RANGE, events);
        }
        HISTORY_BUDGET_MB_KEY => {
            config.history_budget_mb = parse_in_range(key, &value, HISTORY_BUDGET_MB_RANGE, events);
        }
        HISTORY_BACKFILL_KEY => config.history_backfill = parse_bool(key, &value, events),
        TIMELINE_LOOP_FRAMES_KEY => {
            config.timeline_loop_frames = parse_in_range(key, &value, TIMELINE_LOOP_FRAMES_RANGE, events);
        }
        TIMELINE_FRAME_MS_KEY => {
            config.timeline_frame_ms = parse_in_range(key, &value, TIMELINE_FRAME_MS_RANGE, events);
        }
        TIMELINE_DWELL_MS_KEY => {
            config.timeline_dwell_ms = parse_in_range(key, &value, TIMELINE_DWELL_MS_RANGE, events);
        }
        OBS_ENABLED_KEY => config.obs_enabled = parse_bool(key, &value, events),
        VIEW_OBS_KEY => config.show_obs = parse_bool(key, &value, events),
        OBS_TEMPERATURE_UNIT_KEY => match value.to_ascii_uppercase().as_str() {
            "F" => config.obs_temperature_unit = Some(TemperatureUnit::Fahrenheit),
            "C" => config.obs_temperature_unit = Some(TemperatureUnit::Celsius),
            _ => events.push(Event::ConfigValueInvalid { key: key.to_string(), value }),
        },
        // Unrecognized but syntactically valid keys are ignored, not
        // reported: they may be a newer version's setting this binary
        // doesn't know about yet (NFR-P-1's multi-instance, multi-version
        // file sharing), and `save` already preserves them untouched.
        _ => {}
    }
}

/// A numeric value, accepted only within `range`. Anything else
/// (non-numeric, or numeric but out of range) is `None` plus one
/// `ConfigValueInvalid`, so the caller falls back to its own default —
/// stage-4-first-pixels.md §10's "out of range → default + `ConfigValueInvalid`", not a silent
/// clamp. Shared by the window-geometry keys (`u32`), the history keys
/// (`usize`, ADR-0030) and the timeline keys (ADR-0031) rather than one
/// copy per integer type.
fn parse_in_range<T: std::str::FromStr + PartialOrd>(
    key: &str,
    value: &str,
    range: std::ops::RangeInclusive<T>,
    events: &mut Vec<Event>,
) -> Option<T> {
    match value.parse::<T>() {
        Ok(n) if range.contains(&n) => Some(n),
        _ => {
            events.push(Event::ConfigValueInvalid { key: key.to_string(), value: value.to_string() });
            None
        }
    }
}

/// A window dimension: parsed as `u32`, accepted only within `range`.
fn parse_dimension(
    key: &str,
    value: &str,
    range: std::ops::RangeInclusive<u32>,
    events: &mut Vec<Event>,
) -> Option<u32> {
    parse_in_range(key, value, range, events)
}

/// A `true`/`false` value, case-insensitive. Anything else is `None` plus
/// one `ConfigValueInvalid`, the same "out of range -> default + event"
/// shape `parse_dimension` follows (stage-4-first-pixels.md §10).
fn parse_bool(key: &str, value: &str, events: &mut Vec<Event>) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => {
            events.push(Event::ConfigValueInvalid { key: key.to_string(), value: value.to_string() });
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config_path(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("radar-workstation-config-load-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir.join("config")
    }

    #[test]
    fn missing_file_yields_defaults_with_no_events() {
        let path = temp_config_path("missing-file");
        let _ = std::fs::remove_file(&path);

        let (config, events) = load(&path);
        assert_eq!(config, Config::default());
        assert!(events.is_empty(), "a missing config file is the expected first run, not an error");
    }

    #[test]
    fn round_trips_a_valid_file() {
        let path = temp_config_path("round-trip");
        std::fs::write(&path, "site = KDOX\ningest.poll_interval_seconds = 10\n").unwrap();

        let (config, events) = load(&path);
        assert!(events.is_empty());
        assert_eq!(config.site.map(|s| s.id), Some("KDOX"));
        assert_eq!(config.poll_interval, Duration::from_secs(10));
    }

    #[test]
    fn unknown_site_falls_back_to_default_and_is_reported() {
        let path = temp_config_path("unknown-site");
        std::fs::write(&path, "site = ZZZZ\n").unwrap();

        let (config, events) = load(&path);
        assert!(config.site.is_none());
        assert!(matches!(events.as_slice(), [Event::ConfigUnknownSite { site }] if site == "ZZZZ"));
    }

    #[test]
    fn poll_interval_below_minimum_is_clamped_and_reported() {
        let path = temp_config_path("clamp-low");
        std::fs::write(&path, "ingest.poll_interval_seconds = 1\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.poll_interval, POLL_INTERVAL_MIN);
        assert!(matches!(
            events.as_slice(),
            [Event::ConfigPollIntervalClamped { requested_secs: 1, clamped_secs }] if *clamped_secs == POLL_INTERVAL_MIN.as_secs()
        ));
    }

    #[test]
    fn poll_interval_above_maximum_is_clamped_and_reported() {
        let path = temp_config_path("clamp-high");
        std::fs::write(&path, "ingest.poll_interval_seconds = 999\n").unwrap();

        let (config, _events) = load(&path);
        assert_eq!(config.poll_interval, POLL_INTERVAL_MAX);
    }

    #[test]
    fn unparseable_poll_interval_falls_back_to_default_and_is_reported() {
        let path = temp_config_path("bad-interval-value");
        std::fs::write(&path, "ingest.poll_interval_seconds = not_a_number\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.poll_interval, s3_poll::DEFAULT_POLL_INTERVAL);
        assert!(matches!(events.as_slice(), [Event::ConfigValueInvalid { key, .. }] if key == POLL_INTERVAL_KEY));
    }

    #[test]
    fn malformed_lines_are_reported_but_do_not_prevent_valid_keys_from_loading() {
        let path = temp_config_path("partial-corruption");
        std::fs::write(&path, "this is garbage\nsite = KDOX\n= no key\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.site.map(|s| s.id), Some("KDOX"));
        assert_eq!(events.len(), 2, "both malformed lines reported, one per line");
        assert!(events.iter().all(|e| matches!(e, Event::ConfigLineUnparseable { .. })));
    }

    #[test]
    fn binary_garbage_file_yields_defaults_and_is_reported_not_a_panic() {
        let path = temp_config_path("binary-garbage");
        // Invalid UTF-8: a lone continuation byte can never start a valid
        // UTF-8 sequence, so `read_to_string` fails cleanly.
        std::fs::write(&path, [0xFFu8, 0xFE, 0x00, 0x01, 0x02]).unwrap();

        let (config, events) = load(&path);
        assert_eq!(config, Config::default());
        assert!(matches!(events.as_slice(), [Event::ConfigUnreadable { .. }]));
    }

    #[test]
    fn window_geometry_and_product_load_when_valid() {
        let path = temp_config_path("view-keys-valid");
        std::fs::write(&path, "window.width = 1600\nwindow.height = 900\nview.product = vel\n").unwrap();

        let (config, events) = load(&path);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(config.window_width, Some(1600));
        assert_eq!(config.window_height, Some(900));
        assert_eq!(config.view_product, Some(DisplayProduct::Velocity));
    }

    #[test]
    fn out_of_range_window_dimension_falls_back_to_none_and_is_reported() {
        let path = temp_config_path("window-out-of-range");
        std::fs::write(&path, "window.width = 100\nwindow.height = 999999\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.window_width, None);
        assert_eq!(config.window_height, None);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| matches!(e, Event::ConfigValueInvalid { .. })));
    }

    #[test]
    fn unknown_view_product_falls_back_to_none_and_is_reported() {
        let path = temp_config_path("bad-view-product");
        std::fs::write(&path, "view.product = sleet\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.view_product, None);
        assert!(matches!(events.as_slice(), [Event::ConfigValueInvalid { key, .. }] if key == VIEW_PRODUCT_KEY));
    }

    #[test]
    fn highways_and_reference_toggles_load_when_valid_case_insensitively() {
        let path = temp_config_path("view-toggles-valid");
        std::fs::write(&path, "view.highways = FALSE\nview.reference = true\n").unwrap();

        let (config, events) = load(&path);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(config.show_highways, Some(false));
        assert_eq!(config.show_reference, Some(true));
    }

    #[test]
    fn invalid_toggle_value_falls_back_to_none_and_is_reported() {
        let path = temp_config_path("view-toggles-invalid");
        std::fs::write(&path, "view.highways = maybe\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.show_highways, None);
        assert!(matches!(events.as_slice(), [Event::ConfigValueInvalid { key, .. }] if key == VIEW_HIGHWAYS_KEY));
    }

    #[test]
    fn non_numeric_window_dimension_is_reported() {
        let path = temp_config_path("non-numeric-window");
        std::fs::write(&path, "window.width = wide\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.window_width, None);
        assert!(matches!(events.as_slice(), [Event::ConfigValueInvalid { .. }]));
    }

    #[test]
    fn history_keys_load_when_valid() {
        let path = temp_config_path("history-keys-valid");
        std::fs::write(&path, "history.frames = 8\nhistory.budget_mb = 96\n").unwrap();

        let (config, events) = load(&path);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(config.history_frames, Some(8));
        assert_eq!(config.history_budget_mb, Some(96));
    }

    #[test]
    fn history_backfill_loads_and_rejects_a_non_boolean() {
        let path = temp_config_path("history-backfill");
        std::fs::write(&path, "history.backfill = false\n").unwrap();
        let (config, events) = load(&path);
        assert_eq!(config.history_backfill, Some(false));
        assert!(events.is_empty());

        std::fs::write(&path, "history.backfill = sometimes\n").unwrap();
        let (config, events) = load(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(config.history_backfill, None, "an invalid value falls back to the default");
        assert!(matches!(events.as_slice(), [Event::ConfigValueInvalid { .. }]));
    }

    #[test]
    fn history_budget_mb_of_zero_is_accepted() {
        let path = temp_config_path("history-budget-zero");
        std::fs::write(&path, "history.budget_mb = 0\n").unwrap();

        let (config, events) = load(&path);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(config.history_budget_mb, Some(0), "0 means RetentionPolicy::DISABLED, and must be accepted");
    }

    #[test]
    fn history_frames_of_zero_is_rejected() {
        let path = temp_config_path("history-frames-zero");
        std::fs::write(&path, "history.frames = 0\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.history_frames, None);
        assert!(matches!(events.as_slice(), [Event::ConfigValueInvalid { key, .. }] if key == HISTORY_FRAMES_KEY));
    }

    #[test]
    fn out_of_range_history_keys_fall_back_to_none_and_are_reported() {
        let path = temp_config_path("history-keys-out-of-range");
        std::fs::write(&path, "history.frames = 65\nhistory.budget_mb = 4097\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.history_frames, None);
        assert_eq!(config.history_budget_mb, None);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| matches!(e, Event::ConfigValueInvalid { .. })));
    }

    #[test]
    fn a_file_with_no_history_keys_yields_the_default_retention_policy() {
        let path = temp_config_path("history-keys-absent");
        std::fs::write(&path, "site = KDOX\n").unwrap();

        let (config, _events) = load(&path);
        assert_eq!(config.history_frames, None);
        assert_eq!(config.history_budget_mb, None);
    }

    #[test]
    fn timeline_keys_load_when_valid() {
        let path = temp_config_path("timeline-keys-valid");
        std::fs::write(&path, "timeline.loop_frames = 8\ntimeline.frame_ms = 400\ntimeline.dwell_ms = 0\n").unwrap();

        let (config, events) = load(&path);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(config.timeline_loop_frames, Some(8));
        assert_eq!(config.timeline_frame_ms, Some(400));
        assert_eq!(config.timeline_dwell_ms, Some(0), "no end dwell is a valid choice");
    }

    #[test]
    fn a_one_frame_loop_is_rejected() {
        let path = temp_config_path("timeline-loop-one");
        std::fs::write(&path, "timeline.loop_frames = 1\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.timeline_loop_frames, None);
        assert!(matches!(events.as_slice(), [Event::ConfigValueInvalid { key, .. }] if key == TIMELINE_LOOP_FRAMES_KEY));
    }

    #[test]
    fn out_of_range_timeline_keys_fall_back_to_none_and_are_reported() {
        let path = temp_config_path("timeline-keys-out-of-range");
        std::fs::write(&path, "timeline.loop_frames = 65\ntimeline.frame_ms = 49\ntimeline.dwell_ms = 10001\n").unwrap();

        let (config, events) = load(&path);
        assert_eq!(config.timeline_loop_frames, None);
        assert_eq!(config.timeline_frame_ms, None);
        assert_eq!(config.timeline_dwell_ms, None);
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|e| matches!(e, Event::ConfigValueInvalid { .. })));
    }

    #[test]
    fn a_file_with_no_timeline_keys_leaves_them_unset() {
        let path = temp_config_path("timeline-keys-absent");
        std::fs::write(&path, "site = KDOX\n").unwrap();

        let (config, _events) = load(&path);
        assert_eq!(
            (config.timeline_loop_frames, config.timeline_frame_ms, config.timeline_dwell_ms),
            (None, None, None)
        );
    }

    #[test]
    fn obs_keys_load_when_valid_and_default_to_off() {
        let path = temp_config_path("obs-keys");
        std::fs::write(&path, "site = KDOX\n").unwrap();
        let (config, _) = load(&path);
        assert_eq!((config.obs_enabled, config.obs_temperature_unit, config.show_obs), (None, None, None));

        std::fs::write(&path, "obs.enabled = true\nobs.temperature_unit = c\nview.obs = FALSE\n").unwrap();
        let (config, events) = load(&path);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(config.obs_enabled, Some(true));
        assert_eq!(config.obs_temperature_unit, Some(TemperatureUnit::Celsius));
        assert_eq!(config.show_obs, Some(false));
    }

    #[test]
    fn invalid_obs_values_fall_back_and_are_reported() {
        let path = temp_config_path("obs-keys-invalid");
        std::fs::write(&path, "obs.enabled = yes\nobs.temperature_unit = K\nview.obs = 1\n").unwrap();
        let (config, events) = load(&path);
        assert_eq!((config.obs_enabled, config.obs_temperature_unit, config.show_obs), (None, None, None));
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|e| matches!(e, Event::ConfigValueInvalid { .. })));
    }

    #[test]
    fn duplicate_keys_never_panic_and_use_the_last_value() {
        let path = temp_config_path("duplicate-keys");
        std::fs::write(&path, "site = KDOX\nsite = KTLH\n").unwrap();

        let (config, _events) = load(&path);
        assert_eq!(config.site.map(|s| s.id), Some("KTLH"));
    }

    /// stage-2-make-the-application-exist.md §9's "time to load and parse configuration at startup (should be
    /// sub-millisecond)" measurement, kept as a regression guard rather
    /// than a one-off: a realistic-sized file loading in well under 50ms
    /// is the property that matters for the < 2s first-render budget
    /// (Stage 4 onward), not a specific number. Run with `--nocapture` to
    /// see the measured value.
    #[test]
    fn load_of_a_realistic_file_is_fast() {
        let path = temp_config_path("timing");
        std::fs::write(&path, "# comment\nsite = KDOX\ningest.poll_interval_seconds = 5\n").unwrap();

        let start = std::time::Instant::now();
        let (_config, _events) = load(&path);
        let elapsed = start.elapsed();

        println!("config::load of a realistic file took {elapsed:?}");
        assert!(elapsed < Duration::from_millis(50), "load took {elapsed:?}, expected well under 50ms");
    }

    #[test]
    fn a_ten_megabyte_single_line_never_panics() {
        let path = temp_config_path("huge-line");
        let mut contents = "site = KDOX\n".to_string();
        contents.push_str(&format!("some_unknown_key = {}\n", "a".repeat(10 * 1024 * 1024)));
        std::fs::write(&path, &contents).unwrap();

        let (config, _events) = load(&path);
        assert_eq!(config.site.map(|s| s.id), Some("KDOX"));
    }
}
