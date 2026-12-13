use std::process::ExitCode;
use std::sync::Arc;

use radar_workstation::compute::DisplayProduct;
use radar_workstation::config;
use radar_workstation::ingest::s3_poll::IngestStatus;
use radar_workstation::pipeline::Pipeline;
use radar_workstation::state::{AppState, RetentionPolicy};

mod cli;
mod headless;
mod render;

fn main() -> ExitCode {
    let args = match cli::parse(std::env::args_os()) {
        cli::ParseOutcome::Help => {
            cli::print_help();
            return ExitCode::SUCCESS;
        }
        cli::ParseOutcome::Version => {
            println!("radar-workstation {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        cli::ParseOutcome::Error(message) => {
            eprintln!("radar-workstation: {message}");
            cli::print_usage();
            return ExitCode::from(2);
        }
        cli::ParseOutcome::Args(args) => args,
    };

    // stage-2-make-the-application-exist.md §6.4: --config PATH overrides the default XDG location. Neither
    // resolving means configuration simply doesn't persist this run
    // (HOME unset, e.g. on a service account) — FR-CP-3's "must not
    // prevent startup" applies to a missing directory too, not just a
    // missing file.
    let config_path = args.config_path.clone().or_else(|| radar_workstation::paths::config_dir().map(|dir| dir.join("config")));
    let (cfg, config_events) = match &config_path {
        Some(path) => config::load(path),
        None => (config::Config::default(), Vec::new()),
    };

    // Site resolution order: CLI argument -> config `site` -> usage error
    // (stage-2-make-the-application-exist.md §6.4). Only an explicit in-UI site change (Stage 7) writes `site`
    // back to the config file — this run never does, whichever source won.
    let site = match cli::resolve_site(args.site.as_deref(), cfg.site) {
        Ok(site) => site,
        Err(cli::SiteResolutionError::UnknownCliSite(id)) => {
            eprintln!("radar-workstation: unknown site {id:?}");
            cli::print_usage();
            return ExitCode::from(2);
        }
        Err(cli::SiteResolutionError::NoSiteSpecified) => {
            cli::print_usage();
            return ExitCode::from(2);
        }
    };

    println!("Radar Workstation v{} starting — site {} ({})", env!("CARGO_PKG_VERSION"), site.id, site.name);

    let retention_policy = retention_policy_from_config(&cfg);
    let (status, status_reader) = radar_workstation::rt::watch(IngestStatus::default());
    let state = Arc::new(AppState::new(site, status_reader, retention_policy));
    // Anything config::load found wrong with the file (a bad line, an
    // unknown site, a clamped interval) is reported now that there's an
    // AppState to report it into — config loading itself never fails.
    for event in config_events {
        state.report(event);
    }

    // ADR-0033: launch backfill fills the ring behind the live volume, on
    // by default. `--headless` runs the same pipeline, so it backfills too.
    let backfill_volumes = retention_policy.backfill_volumes(cfg.history_backfill.unwrap_or(true));
    // The render loop takes the main thread (winit, stage-2-make-the-application-exist.md S2-c); the pipeline's
    // units run on their own threads (`pipeline` module doc).
    let mut pipeline = match Pipeline::spawn(site, Arc::clone(&state), status, cfg.poll_interval, backfill_volumes) {
        Ok(pipeline) => pipeline,
        Err(e) => return pipeline_failed(&e),
    };

    // ADR-0035 §2: the surface-observation
    // task — and its one connection, to aviationweather.gov — exists only
    // when the config says `obs.enabled = true`, and only on the windowed
    // path (headless draws nothing, so it fetches nothing).
    let obs_enabled = cfg.obs_enabled.unwrap_or(false);
    if obs_enabled && !args.headless {
        let obs_cfg = radar_workstation::obs::task::TaskConfig::new(site, retention_policy.frames);
        if let Err(e) = pipeline.spawn_obs(obs_cfg, Arc::clone(&state)) {
            pipeline.shutdown();
            return pipeline_failed(&e);
        }
    }

    let exit = if args.headless {
        // The one call Stage 2 left as a placeholder for the render loop —
        // now a supported mode (stage-4-first-pixels.md S4-e), not a stub.
        headless::run(&state, retention_policy);
        ExitCode::SUCCESS
    } else {
        run_render(Arc::clone(&state), site, &cfg, config_path.as_deref())
    };

    pipeline.shutdown();
    exit
}

/// A pipeline thread could not be started: nothing would ever be fetched,
/// so the workstation does not run at all.
fn pipeline_failed(e: &std::io::Error) -> ExitCode {
    eprintln!("radar-workstation: failed to start the data pipeline: {e}");
    ExitCode::FAILURE
}

/// Builds the operator's retention policy (ADR-0030, FR-DA-10) from the two
/// `history.*` config keys. `history.budget_mb = 0` is a first-class
/// setting — it means [`RetentionPolicy::DISABLED`], the Stage 5 footprint
/// — and wins over any configured frame count, since a zero byte budget can
/// never actually retain more than the newest frame regardless of what was
/// asked for.
fn retention_policy_from_config(cfg: &config::Config) -> RetentionPolicy {
    use radar_workstation::state::history::{DEFAULT_HISTORY_BUDGET_BYTES, DEFAULT_HISTORY_FRAMES};

    match cfg.history_budget_mb {
        Some(0) => RetentionPolicy::DISABLED,
        Some(mb) => RetentionPolicy {
            frames: cfg.history_frames.unwrap_or(DEFAULT_HISTORY_FRAMES),
            budget_bytes: mb * 1024 * 1024,
        },
        None => RetentionPolicy {
            frames: cfg.history_frames.unwrap_or(DEFAULT_HISTORY_FRAMES),
            budget_bytes: DEFAULT_HISTORY_BUDGET_BYTES,
        },
    }
}

/// Runs the render loop and persists window geometry / active product /
/// loop length on a clean shutdown (stage-4-first-pixels.md §10). A window/GPU failure exits non-zero naming
/// `--headless` — never a silent fall-back to the headless log (stage-4-first-pixels.md S4-e).
fn run_render(
    state: Arc<AppState>,
    site: &'static radar_workstation::sites::Site,
    cfg: &config::Config,
    config_path: Option<&std::path::Path>,
) -> ExitCode {
    const DEFAULT_W: u32 = 1280;
    const DEFAULT_H: u32 = 800;

    let initial = render::InitialView {
        size: (cfg.window_width.unwrap_or(DEFAULT_W), cfg.window_height.unwrap_or(DEFAULT_H)),
        product: cfg.view_product.unwrap_or(DisplayProduct::Reflectivity),
        show_highways: cfg.show_highways.unwrap_or(true),
        show_reference: cfg.show_reference.unwrap_or(true),
        show_obs: cfg.show_obs.unwrap_or(true),
        obs_enabled: cfg.obs_enabled.unwrap_or(false),
        temperature_unit: cfg.obs_temperature_unit.unwrap_or_default(),
        // Headless never builds one: the timeline is a render-loop concept.
        timeline: render::timeline::Timeline::from_config(cfg),
    };

    let persisted = match render::run(state, site, initial) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("radar-workstation: {e}");
            // `--headless` is the remedy only when the display/GPU could not
            // be brought up at all. A mid-session presentation loss or an
            // event-loop failure reports its own cause (ADR-0024 §S5).
            use render::RenderError::*;
            if matches!(e, Surface(_) | NoAdapter(_) | Device(_) | NoPresentableAdapter { .. }) {
                eprintln!(
                    "radar-workstation: run with --headless to use the workstation without a display."
                );
            }
            return ExitCode::FAILURE;
        }
    };

    if let Some(path) = config_path {
        let mut changes: Vec<(String, String)> = Vec::new();
        if cfg.window_width != Some(persisted.width) {
            changes.push((config::WINDOW_WIDTH_KEY.to_string(), persisted.width.to_string()));
        }
        if cfg.window_height != Some(persisted.height) {
            changes.push((config::WINDOW_HEIGHT_KEY.to_string(), persisted.height.to_string()));
        }
        if cfg.view_product != Some(persisted.product) {
            changes.push((config::VIEW_PRODUCT_KEY.to_string(), persisted.product.to_string()));
        }
        if cfg.show_highways != Some(persisted.show_highways) {
            changes.push((config::VIEW_HIGHWAYS_KEY.to_string(), persisted.show_highways.to_string()));
        }
        if cfg.show_reference != Some(persisted.show_reference) {
            changes.push((config::VIEW_REFERENCE_KEY.to_string(), persisted.show_reference.to_string()));
        }
        if cfg.show_obs != Some(persisted.show_obs) {
            changes.push((config::VIEW_OBS_KEY.to_string(), persisted.show_obs.to_string()));
        }
        // Only `loop_frames` is written back; the interval and dwell are
        // set-once preferences with no keys (stage-6a-part-c-timeline.md D-13).
        if cfg.timeline_loop_frames != Some(persisted.loop_frames) {
            changes.push((config::TIMELINE_LOOP_FRAMES_KEY.to_string(), persisted.loop_frames.to_string()));
        }
        if !changes.is_empty() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = config::save(path, &changes) {
                eprintln!("radar-workstation: could not save configuration: {e}");
            }
        }
    }

    ExitCode::SUCCESS
}
