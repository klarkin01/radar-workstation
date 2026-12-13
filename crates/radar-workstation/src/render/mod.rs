//! The render loop (S4). Owns the winit event loop, the wgpu surface, and
//! the two-pass frame; reads `AppState` once per frame through
//! `snapshot()` and holds no lock. This is the module `headless::run` was a
//! placeholder for (stage-4-first-pixels.md §3.5 keeps `headless` reachable behind `--headless`).
//!
//! **Spatial stability (FR-NI-4, stage-4-first-pixels.md S4-g; stage-6a-part-c-timeline.md D-12).** `ViewState` lives
//! in [`view`] and changes on operator input — and, while playing, on the
//! playback clock ([`timeline::tick`]) — never on a state update. No
//! function that takes a `StateSnapshot` takes `&mut ViewState`;
//! `tests::view_state_is_unchanged_by_any_sequence_of_state_updates` guards
//! that boundary in every timeline mode.
//!
//! **One resolution per frame (ADR-0031 §4).** `redraw` calls
//! [`timeline::resolve`] once; the radar draw, residency, the status bar,
//! the scrubber, the cursor readout and the next frame's keyboard actions
//! all read that one [`timeline::Resolved`].
//!
//! **Frame pacing (stage-4-first-pixels.md §3.3).** Redraw on input, resize, egui's own repaint
//! request, or an idle tick (2 Hz) when `revision` or the time-derived
//! chrome text changed. While playing, one redraw per frame step
//! (`WaitUntil(next_step)`, stage-6a-part-c-timeline.md D-11) — never continuous redraw — and a stopped
//! timeline paces exactly as before. `PresentMode::Fifo` so an interaction
//! burst cannot spin the GPU past the display rate.

pub mod adapter;
pub mod gpu;
pub mod input;
pub mod labels;
pub mod obs;
#[cfg(test)]
mod offscreen;
pub mod overlay;
pub mod radar;
pub mod reference;
#[cfg(test)]
mod test_support;
pub mod timeline;
pub mod ui;
pub mod view;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, PhysicalKey};
use winit::window::{Window, WindowId};

use radar_workstation::assembly::VolumeId;
use radar_workstation::compute::cut::CutKey;
use radar_workstation::compute::palette::{self, Palette};
use radar_workstation::compute::{DisplayProduct, SweepGrid};
use radar_workstation::config::TemperatureUnit;
use radar_workstation::event::Event;
use radar_workstation::sites::Site;
use radar_workstation::state::AppState;

use self::gpu::Gpu;
use self::input::Action;

pub use self::gpu::RenderError;
use self::labels::PlacedLabel;
use self::obs::CurrentPlot;
use self::overlay::OverlayRenderer;
use self::radar::{GridKey, RadarRenderer, Selection};
use self::reference::ReferenceRenderer;
use self::timeline::{Resolved, Timeline};
use self::view::ViewState;

const IDLE_TICK: Duration = Duration::from_millis(500);
/// Dark, near-black — layer 1 of FR-DR-3.
const BACKGROUND: wgpu::Color = wgpu::Color { r: 0.043, g: 0.047, b: 0.055, a: 1.0 };

/// Pass 1's scene, above the background clear, in FR-DR-3's compositing
/// order as amended by ADR-0032. Written once so `offscreen`'s read-back
/// renders exactly what a frame draws.
struct Scene<'a> {
    radar: &'a mut RadarRenderer,
    /// The resolved grid and the frame it came from; `None` draws no radar.
    radar_grid: Option<(&'a SweepGrid, VolumeId)>,
    /// `None` when the compiled-in overlay bundle failed validation.
    overlay: Option<&'a OverlayRenderer>,
    /// `None` when the `R` toggle is off.
    reference: Option<&'a ReferenceRenderer>,
    show_highways: bool,
}

impl Scene<'_> {
    fn draw(self, device: &wgpu::Device, queue: &wgpu::Queue, pass: &mut wgpu::RenderPass<'_>, camera: view::Camera) {
        // Layer 3: the radar image. Layer 2 (tiles) is empty in v1.0
        // (ADR-0027).
        if let Some((grid, volume)) = self.radar_grid {
            self.radar.draw(device, queue, pass, grid, volume, camera);
        }
        // Layers 4–6: counties, states/coastline, highways — over the radar
        // (ADR-0032), so a strong echo never hides a boundary.
        if let Some(overlay) = self.overlay {
            overlay.draw(queue, pass, camera, self.show_highways);
        }
        // Layer 6a: range rings, spokes and the active-site marker, above
        // the boundaries.
        if let Some(reference) = self.reference {
            reference.draw(queue, pass, camera);
        }
        // Layer 8: every other bundled site (stage-5-map-underlays.md S5-W5 §8).
        if let Some(overlay) = self.overlay {
            overlay.draw_site_markers(queue, pass, camera);
        }
    }
}

/// View-derived values worth persisting on a clean shutdown (stage-4-first-pixels.md §10). The
/// render loop owns these; `main` compares against the loaded config and
/// saves only what changed.
pub struct PersistedView {
    pub width: u32,
    pub height: u32,
    pub product: DisplayProduct,
    pub show_highways: bool,
    pub show_reference: bool,
    /// `view.obs`, changed by `O` (ADR-0035 §2).
    pub show_obs: bool,
    /// `timeline.loop_frames`, changed by `,` / `.` (stage-6a-part-c-timeline.md D-13).
    pub loop_frames: usize,
}

/// The view a launch starts from, from configuration (`main`).
pub struct InitialView {
    pub size: (u32, u32),
    pub product: DisplayProduct,
    pub show_highways: bool,
    pub show_reference: bool,
    pub show_obs: bool,
    /// `obs.enabled`: whether the obs task runs (ADR-0035 §2). `O` with this off
    /// shows a hint instead of toggling.
    pub obs_enabled: bool,
    pub temperature_unit: TemperatureUnit,
    /// Always `Live` (stage-6a-part-c-timeline.md D-7); carries the loop length and pacing preferences.
    pub timeline: Timeline,
}

/// Run the render loop until the window closes or `Ctrl+Q`. Returns the
/// final view-derived values for `main` to persist. An `Err` carries its own
/// cause (ADR-0024 §S5): `main` suggests `--headless` only for the variants
/// where it is actually the remedy, and it must not silently fall back to
/// headless mode.
pub fn run(
    state: Arc<AppState>,
    site: &'static Site,
    initial: InitialView,
) -> Result<PersistedView, RenderError> {
    let initial_size = initial.size;
    let event_loop = EventLoop::new().map_err(|e| RenderError::EventLoop(e.to_string()))?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let (palettes, palette_events) = palette::load_all();
    for event in palette_events {
        state.report(event);
    }

    let mut view = ViewState::initial((initial_size.0 as f32, initial_size.1 as f32), initial.product, initial.timeline);
    view.show_highways = initial.show_highways;
    view.show_reference = initial.show_reference;
    view.show_obs = initial.show_obs;

    let mut app = App {
        state,
        site,
        palettes,
        window: None,
        gpu: None,
        egui_ctx: egui::Context::default(),
        egui_state: None,
        egui_renderer: None,
        radar: None,
        reference: None,
        overlay: None,
        view,
        initial_size,
        last_uploaded_selection: None,
        history_upload_pending: false,
        resolved: Resolved::default(),
        play_deadline: None,
        last_drawn_revision: None,
        last_chrome_text: String::new(),
        show_help: false,
        cursor_pos: None,
        drag_anchor: None,
        next_deadline: Instant::now(),
        first_frame_at: None,
        reconfigure_count: 0,
        fatal_error: None,
        placed_labels: Vec::new(),
        labels_cache_key: None,
        plots: Vec::new(),
        obs_enabled: initial.obs_enabled,
        temperature_unit: initial.temperature_unit,
        obs_hint_until: None,
    };

    let loop_result = event_loop.run_app(&mut app);

    // A fatal error raised from inside the loop (a clean init failure, or the
    // late-failure guard's `PresentationLost`) is always the more informative
    // cause.
    if let Some(err) = app.fatal_error {
        return Err(err);
    }
    if let Err(e) = loop_result {
        // The event loop itself returned `Err`. If that happened within
        // seconds of a successful GPU init, it is the hybrid-GPU
        // dmabuf-rejection signature (render-adapter-selection.md §1, §4.4): the compositor imports the
        // first swapchain buffer, fails, and tears the Wayland connection
        // down — asynchronously, so neither bring-up nor the reconfigure
        // guard catches it first. Report it as what it is, naming the
        // adapter and the `RADAR_GPU` hint, not as a bare `Exit Failure: 1`.
        if let (Some(adapter), Some(first_frame)) =
            (app.gpu.as_ref().map(|g| g.adapter.clone()), app.first_frame_at)
        {
            if first_frame.elapsed() < PRESENTATION_LOSS_GRACE {
                return Err(RenderError::PresentationLost {
                    adapter: format!(
                        "{} ({:?}, {})",
                        adapter.name,
                        adapter.backend,
                        adapter::pci_or_dash(&adapter.pci_address)
                    ),
                });
            }
        }
        return Err(RenderError::EventLoop(e.to_string()));
    }

    let size = app.window.as_ref().map(|w| w.inner_size()).unwrap_or(PhysicalSize::new(initial_size.0, initial_size.1));
    Ok(PersistedView {
        width: size.width,
        height: size.height,
        product: app.view.product,
        show_highways: app.view.show_highways,
        show_reference: app.view.show_reference,
        show_obs: app.view.show_obs,
        loop_frames: app.view.timeline.loop_frames,
    })
}

/// What residency was last synced for: the revision plus
/// [`Selection::key`] (ADR-0030 §3.6, ADR-0031 §5).
type UploadKey = (u64, DisplayProduct, Option<CutKey>, Option<VolumeId>, Option<GridKey>);

struct App {
    state: Arc<AppState>,
    site: &'static Site,
    palettes: BTreeMap<DisplayProduct, Palette>,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    egui_renderer: Option<egui_wgpu::Renderer>,
    radar: Option<RadarRenderer>,
    reference: Option<ReferenceRenderer>,
    /// `None` when the compiled-in overlay bundle failed validation
    /// (reported once via `Event::OverlayBundleInvalid`) — the application
    /// draws no map underlay and keeps running (stage-5-map-underlays.md §5.2).
    overlay: Option<OverlayRenderer>,
    view: ViewState,
    initial_size: (u32, u32),
    /// The residency selection last synced to the GPU (ADR-0030 §3.6): a
    /// product, tilt, focus or displayed-grid change alone must still
    /// re-plan residency, even though `revision` did not change.
    last_uploaded_selection: Option<UploadKey>,
    /// Set when the last `sync` call left `SyncPlan::more_pending` — the
    /// history tail is still uploading under the per-frame rate limit
    /// (ADR-0030 §3.7). Drives an immediate redraw *and* another `sync`
    /// call next frame even though `last_uploaded_selection` hasn't
    /// changed, until the tail catches up.
    history_upload_pending: bool,
    /// The last frame's timeline resolution (ADR-0031 §4) — what keyboard actions
    /// between frames act on, since it is what the operator is looking at.
    resolved: Resolved,
    /// The playback clock's next step while playing (stage-6a-part-c-timeline.md D-11), else `None`.
    play_deadline: Option<Instant>,
    last_drawn_revision: Option<u64>,
    last_chrome_text: String,
    show_help: bool,
    cursor_pos: Option<PhysicalPosition<f64>>,
    drag_anchor: Option<(f64, f64)>,
    next_deadline: Instant,
    /// When the first frame was attempted — the late-failure guard (render-adapter-selection.md §4.4)
    /// only fires on a reconfigure burst within the first 2 s.
    first_frame_at: Option<Instant>,
    /// Reconfigures triggered by `SurfaceError::{Lost, Outdated}`. More than
    /// three inside the startup window is a presentation-lost failure.
    reconfigure_count: u32,
    /// A fatal error raised from inside the event loop — `run` returns it
    /// after `run_app` unwinds (render-adapter-selection.md §4.4).
    fatal_error: Option<RenderError>,
    /// The current frame's declutter-selected labels (site ICAO + city
    /// names, stage-5-map-underlays.md §9). Recomputed only when `labels_cache_key` changes (stage-5-map-underlays.md §9.2).
    placed_labels: Vec<PlacedLabel>,
    labels_cache_key: Option<LabelsCacheKey>,
    /// The reports current at the displayed time (ADR-0035 §6),
    /// recomputed with the label pass; `LabelKey::Station(i)` indexes it.
    plots: Vec<CurrentPlot>,
    obs_enabled: bool,
    temperature_unit: TemperatureUnit,
    /// ADR-0035 §2's hint is shown until this instant after `O` with obs disabled.
    obs_hint_until: Option<Instant>,
}

/// How long ADR-0035 §2's "surface obs off" hint stays in the status bar.
const OBS_HINT_FOR: Duration = Duration::from_secs(6);

/// Exact-bits memoisation key for the label declutter pass (stage-5-map-underlays.md §9.2):
/// `(center_m, m_per_px, viewport, avail)`, plus what changes the station
/// plots (ADR-0035 §7): the obs revision, the display
/// toggle and the time the plots are matched to. Compared by
/// `f64`/`f32::to_bits` rather than a tolerance, so the cache can never be
/// subtly stale. A frame without pan, zoom, new data or a new minute costs
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LabelsCacheKey {
    center_m: (u64, u64),
    m_per_px: u64,
    viewport: (u32, u32),
    avail: [u32; 4],
    obs_revision: u64,
    show_obs: bool,
    /// [`obs_time`]'s `t`: wall-clock minute when live (a report ages out of
    /// the 90-minute window on a minute boundary), the volume time otherwise.
    obs_t: i64,
}

/// The time station plots are matched to (ADR-0035 §6, FR-SO-4), from the frame's
/// one timeline resolution — `timeline::time_context`'s first caller.
/// Live is the wall clock, truncated to the minute.
fn obs_time(resolved: &Resolved, now_unix: i64) -> i64 {
    match timeline::time_context(resolved) {
        timeline::TimeContext::Live => now_unix - now_unix.rem_euclid(60),
        timeline::TimeContext::At(t) => t,
    }
}

/// The one declutter candidate list, in ADR-0035 §7's priority order: site labels,
/// then station plots (already in table rank and distance order), then
/// cities. With the obs layer hidden (or no plots) this is exactly the
/// Stage 5 list.
fn label_candidates(
    sites: &[labels::LabelCandidate],
    stations: &[radar_workstation::obs::PlacedStation],
    plots: &[CurrentPlot],
    cities: &[labels::LabelCandidate],
) -> Vec<labels::LabelCandidate> {
    let ((ox, oy), size) = obs::PLOT_BOX;
    let plot_candidates = plots.iter().enumerate().filter_map(|(i, p)| {
        let station = stations.get(p.station)?;
        Some(labels::LabelCandidate::plot(station.world, i as u32, (ox, oy), size))
    });
    sites.iter().copied().chain(plot_candidates).chain(cities.iter().copied()).collect()
}

/// The late-failure guard's thresholds (render-adapter-selection.md §4.4).
const STARTUP_WINDOW: Duration = Duration::from_secs(2);
const MAX_STARTUP_RECONFIGURES: u32 = 3;
/// If the event loop returns `Err` within this long of the first frame, treat
/// it as a presentation loss (the adapter cannot drive this compositor's
/// surface) rather than a generic event-loop failure.
const PRESENTATION_LOSS_GRACE: Duration = Duration::from_secs(10);

impl App {
    fn viewport(&self) -> (f32, f32) {
        self.gpu
            .as_ref()
            .map(|g| (g.config.width as f32, g.config.height as f32))
            .unwrap_or((self.initial_size.0 as f32, self.initial_size.1 as f32))
    }

    fn apply_action(&mut self, action: Action, event_loop: &ActiveEventLoop) {
        let vp = self.viewport();
        let tl = &mut self.view.timeline;
        let r = &self.resolved;
        match action {
            Action::SelectProduct(p) => self.view.product = p,
            Action::ElevationUp => self.step_elevation(1),
            Action::ElevationDown => self.step_elevation(-1),
            Action::Pan { fx, fy } => view::pan_by_pixels(&mut self.view, fx * vp.0, fy * vp.1),
            Action::ZoomIn => view::zoom_about(&mut self.view, vp.0 / 2.0, vp.1 / 2.0, input::ZOOM_IN_FACTOR, vp),
            Action::ZoomOut => view::zoom_about(&mut self.view, vp.0 / 2.0, vp.1 / 2.0, input::ZOOM_OUT_FACTOR, vp),
            Action::ResetView => self.view.reset_navigation(vp),
            Action::ToggleReference => self.view.show_reference = !self.view.show_reference,
            Action::ToggleHighways => self.view.show_highways = !self.view.show_highways,
            Action::ToggleObs => {
                if self.obs_enabled {
                    self.view.show_obs = !self.view.show_obs;
                } else {
                    // ADR-0035 §2: a hint, never a fetch — the connection is the
                    // config file's decision alone.
                    self.obs_hint_until = Some(Instant::now() + OBS_HINT_FOR);
                }
            }
            Action::ToggleHelp => self.show_help = !self.show_help,
            Action::Quit => event_loop.exit(),
            Action::PlayPause => timeline::toggle_play(tl, r, Instant::now()),
            Action::StepBackward => timeline::step(tl, r, false),
            Action::StepForward => timeline::step(tl, r, true),
            Action::JumpToLive => timeline::jump_to_live(tl),
            Action::LoopShorter => timeline::adjust_loop(tl, -1),
            Action::LoopLonger => timeline::adjust_loop(tl, 1),
        }
    }

    /// Move the tilt by one distinct commanded angle among those the
    /// current resolution's source carries (ADR-0031 §2): a split cut's two
    /// halves are one angle, so PageUp never visits the second half. Never
    /// changes the selection to something absent silently — if there is
    /// nothing to step to, the selection stays put (stage-4-first-pixels.md §3.8).
    fn step_elevation(&mut self, dir: i32) {
        if let Some(next) = timeline::step_cut(&self.resolved.cuts, self.resolved.cut, dir) {
            self.view.cut = Some(next);
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() || self.gpu.is_none() {
            return;
        }
        self.first_frame_at.get_or_insert_with(Instant::now);

        let state = Arc::clone(&self.state);
        let snapshot = state.snapshot();
        // The playback clock first (it acts on what was on screen), then
        // this frame's one resolution (ADR-0031 §4; stage-6a-part-c-timeline.md D-11).
        self.play_deadline = timeline::tick(&mut self.view.timeline, &self.resolved, Instant::now());
        self.resolved = timeline::resolve(&self.view.timeline, self.view.product, self.view.cut, &snapshot);
        let resolved = self.resolved.clone();

        let window = self.window.clone().unwrap();
        let egui_ctx = self.egui_ctx.clone();
        let view = self.view;
        let vp = self.viewport();
        let show_help = self.show_help;
        let site = self.site;
        let cursor_pos = self.cursor_pos;
        let recent = state.recent_events(1).pop().map(|(_, s)| s);
        let palette = self.palettes.get(&view.product);

        // City/site labels (stage-5-map-underlays.md §9.2): the declutter pass is recomputed only
        // when its memoisation key changes, so a steady-state frame (no
        // pan/zoom/resize) costs nothing here. `avail` reserves the legend
        // and status-bar strips so a label never lands under either.
        const STATUS_BAR_HEIGHT_PX: f32 = 28.0;
        const LEGEND_WIDTH_PX: f32 = 84.0;
        let avail = [0.0, 0.0, vp.0 - LEGEND_WIDTH_PX, vp.1 - STATUS_BAR_HEIGHT_PX];
        let show_obs = view.show_obs && self.obs_enabled;
        let obs_t = obs_time(&resolved, now_unix());
        let labels_cache_key = LabelsCacheKey {
            center_m: (view.center_m.0.to_bits(), view.center_m.1.to_bits()),
            m_per_px: view.m_per_px.to_bits(),
            viewport: (vp.0.to_bits(), vp.1.to_bits()),
            avail: [avail[0].to_bits(), avail[1].to_bits(), avail[2].to_bits(), avail[3].to_bits()],
            obs_revision: snapshot.obs.revision,
            show_obs,
            obs_t,
        };
        if self.labels_cache_key != Some(labels_cache_key) {
            self.plots = if show_obs { obs::current_plots(&snapshot.obs, obs_t) } else { Vec::new() };
            let (sites, cities) = self.overlay.as_ref().map(|o| o.label_candidates()).unwrap_or((&[], &[]));
            let candidates = label_candidates(sites, &snapshot.obs.stations, &self.plots, cities);
            self.placed_labels = labels::select(&candidates, &view, vp, avail);
            self.labels_cache_key = Some(labels_cache_key);
        }

        let gpu = self.gpu.as_mut().unwrap();
        let egui_state = self.egui_state.as_mut().unwrap();
        let egui_renderer = self.egui_renderer.as_mut().unwrap();
        let radar = self.radar.as_mut().unwrap();
        let reference = self.reference.as_ref().unwrap();
        let overlay = self.overlay.as_ref();

        let selection = Selection {
            product: view.product,
            cut: resolved.cut,
            focus: timeline::residency_focus(&resolved),
            displayed: resolved.source.zip(resolved.grid.as_ref()),
        };
        let (product, cut, focus, displayed) = selection.key();
        let upload_key = (snapshot.revision, product, cut, focus, displayed);
        // Re-sync when the selection changed *or* the last sync left the
        // history tail mid-upload (ADR-0030 §3.7) — `last_uploaded_selection`
        // alone would never call `sync` again once it matches, even though
        // the tail rate limit means one call is not always enough.
        if self.last_uploaded_selection != Some(upload_key) || self.history_upload_pending {
            let (events, more_pending) = radar.sync(&gpu.device, &gpu.queue, &snapshot, &selection, &self.palettes);
            for event in events {
                state.report(event);
            }
            self.last_uploaded_selection = Some(upload_key);
            self.history_upload_pending = more_pending;
        }
        self.last_drawn_revision = Some(snapshot.revision);

        let surface_texture = match gpu.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                gpu.reconfigure();
                // Late-failure guard (render-adapter-selection.md §4.4). A wrong adapter choice on a
                // hybrid-GPU box shows up here: the compositor rejects the
                // swapchain dmabufs, the surface goes Lost, and reconfigure
                // runs against a dying wl_surface. Do not attempt re-
                // selection — the Wayland connection is already unusable —
                // just turn `Exit Failure: 1` into an accurate message.
                self.reconfigure_count += 1;
                let validation_error = gpu.take_uncaptured_error();
                let within_startup = self
                    .first_frame_at
                    .map(|t| t.elapsed() < STARTUP_WINDOW)
                    .unwrap_or(true);
                if validation_error.is_some()
                    || (within_startup && self.reconfigure_count > MAX_STARTUP_RECONFIGURES)
                {
                    self.fatal_error = Some(RenderError::PresentationLost {
                        adapter: format!(
                            "{} ({:?}, {})",
                            gpu.adapter.name,
                            gpu.adapter.backend,
                            adapter::pci_or_dash(&gpu.adapter.pci_address)
                        ),
                    });
                    event_loop.exit();
                }
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => return,
        };
        let target_view = surface_texture.texture.create_view(&wgpu::TextureViewDescriptor::default());

        let pixels_per_point = window.scale_factor() as f32;

        // --- egui frame ---
        let raw_input = egui_state.take_egui_input(&window);
        let cursor_world = cursor_pos.map(|p| view::screen_to_world(p.x as f32, p.y as f32, &view, vp));

        let chrome = ui::ChromeInput {
            site,
            snapshot: &snapshot,
            view: &view,
            resolved: &resolved,
            palette,
            cursor_world,
            recent_event: recent,
            show_help,
            now: Instant::now(),
            now_unix: now_unix(),
            viewport: vp,
            placed_labels: &self.placed_labels,
            plots: &self.plots,
            obs_enabled: self.obs_enabled,
            temperature_unit: self.temperature_unit,
            obs_hint: self.obs_hint_until.is_some_and(|t| Instant::now() < t),
        };
        let mut chrome_output = ui::ChromeOutput::default();
        let full_output = egui_ctx.run_ui(raw_input, |ui| chrome_output = ui::draw(ui, &chrome));
        egui_state.handle_platform_output(&window, full_output.platform_output);
        let tris = egui_ctx.tessellate(full_output.shapes, full_output.pixels_per_point);

        let mut encoder =
            gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });

        for (id, deltas) in &full_output.textures_delta.set {
            for delta in deltas {
                egui_renderer.update_texture(&gpu.device, &gpu.queue, *id, delta);
            }
        }
        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [gpu.config.width, gpu.config.height],
            pixels_per_point,
        };
        egui_renderer.update_buffers(&gpu.device, &gpu.queue, &mut encoder, &tris, &screen_desc);

        // Pass 1: clear to background (layer 1), then the scene in FR-DR-3's
        // order as amended by ADR-0032 — see `Scene::draw`.
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("scene"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(BACKGROUND), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let camera = view::Camera::from_view(&view, vp);
            Scene {
                radar,
                radar_grid: resolved.grid.as_deref().zip(resolved.source),
                overlay,
                reference: view.show_reference.then_some(reference),
                show_highways: view.show_highways,
            }
            .draw(&gpu.device, &gpu.queue, &mut pass, camera);
        }

        // Pass 2: egui chrome (layer 10).
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            egui_renderer.render(&mut pass, &tris, &screen_desc);
        }

        for id in &full_output.textures_delta.free {
            egui_renderer.free_texture(id);
        }

        gpu.queue.submit([encoder.finish()]);
        window.pre_present_notify();
        gpu.queue.present(surface_texture);
        // A frame presented cleanly — drop any latched uncaptured error so
        // the late-failure guard (render-adapter-selection.md §4.4) only ever sees one raised *by* the
        // reconfigure it is checking, not a stale one from earlier.
        let _ = gpu.take_uncaptured_error();

        // Frame pacing: honour egui's own repaint request when it is sooner
        // than the idle tick (stage-4-first-pixels.md §3.3 — the most likely defect in this stage).
        let egui_delay = full_output
            .viewport_output
            .values()
            .map(|v| v.repaint_delay)
            .min()
            .unwrap_or(IDLE_TICK);
        let delay = if self.history_upload_pending { Duration::ZERO } else { egui_delay.min(IDLE_TICK) };
        self.next_deadline = Instant::now() + delay;

        // A scrubber click or drag is operator input (stage-6a-part-c-timeline.md D-12): applied after
        // the frame that saw it, then shown on the next one.
        if let Some(volume) = chrome_output.scrub_to {
            if self.view.timeline.mode != timeline::Mode::Paused(volume) {
                timeline::pin(&mut self.view.timeline, volume);
                window.request_redraw();
            }
        }
    }

    /// The time-derived chrome text, compared frame to frame so the data-age
    /// and poll-health readouts tick even when `revision` is unchanged (stage-4-first-pixels.md §5).
    /// The age is the live feed's (ADR-0031 §6), from the last frame's resolution —
    /// the volume it names only changes with `revision`, which redraws anyway.
    fn chrome_age_text(&self, snapshot: &radar_workstation::state::StateSnapshot) -> String {
        let poll = match snapshot.ingest.last_success {
            Some(t) => Instant::now().saturating_duration_since(t).as_secs() as i64,
            None => -1,
        };
        let data = match self.resolved.live_scan {
            Some(scan) => {
                now_unix()
                    - radar_workstation::time::unix_secs_from_nexrad(
                        scan.volume.julian_date,
                        scan.volume.scan_time_ms,
                    )
            }
            None => -1,
        };
        format!("{poll}/{data}")
    }
}

/// When the event loop should next wake (stage-6a-part-c-timeline.md D-11): the frame-pacing deadline,
/// or the playback clock's next step if that is sooner. A stopped timeline
/// (`play_deadline == None`) wakes exactly when it did before Part C.
fn wake_at(next_deadline: Instant, play_deadline: Option<Instant>) -> Instant {
    play_deadline.map_or(next_deadline, |d| d.min(next_deadline))
}

/// Wall-clock UTC seconds since the Unix epoch; a pre-epoch clock maps to `0`.
fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(format!("Radar Workstation — {} ({})", self.site.id, self.site.name))
            .with_inner_size(PhysicalSize::new(self.initial_size.0, self.initial_size.1));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.fatal_error = Some(RenderError::Surface(e.to_string()));
                event_loop.exit();
                return;
            }
        };

        // Some GPU init failures (a surface/adapter queue-family mismatch on
        // a nested or headless compositor) reach us as an *uncaptured* wgpu
        // validation error, i.e. a panic, not a `Result`. `panic = "unwind"`
        // (release profile) lets us catch it and fail cleanly — stage-4-first-pixels.md §3.5's
        // "exit non-zero naming --headless", never a silent degrade.
        let init = {
            let window = window.clone();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || radar_workstation::rt::block_on(Gpu::new(window))))
        };
        let gpu = match init {
            Ok(Ok(g)) => g,
            Ok(Err(e)) => {
                self.fatal_error = Some(e);
                event_loop.exit();
                return;
            }
            Err(_) => {
                self.fatal_error = Some(RenderError::Device(
                    "the GPU rejected the render surface (this can happen under a nested or \
                     headless compositor)"
                        .to_string(),
                ));
                event_loop.exit();
                return;
            }
        };
        // §S6: name the adapter and *why* it was chosen, so the next report
        // of a hybrid-GPU selection problem is one line long.
        eprintln!(
            "[radar-workstation] GPU: {} ({:?}, {}) — {}; surface {:?} (sRGB: {})",
            gpu.adapter.name,
            gpu.adapter.backend,
            adapter::pci_or_dash(&gpu.adapter.pci_address),
            gpu.selection_reason,
            gpu.config.format,
            gpu.surface_is_srgb,
        );

        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(gpu.max_texture_dimension as usize),
        );
        let egui_renderer = egui_wgpu::Renderer::new(
            &gpu.device,
            gpu.config.format,
            egui_wgpu::RendererOptions {
                msaa_samples: 1,
                depth_stencil_format: None,
                dithering: gpu.surface_is_srgb,
                predictable_texture_filtering: false,
            },
        );
        let radar = RadarRenderer::new(&gpu.device, gpu.config.format, gpu.surface_is_srgb, gpu.max_texture_dimension);
        let reference = ReferenceRenderer::new(&gpu.device, gpu.config.format);

        // Map underlay (stage-5-map-underlays.md S5-e): the projection runs once, synchronously,
        // here — the site is fixed for this process's lifetime, so there is
        // exactly one projection ever. `projected` is consumed by
        // `OverlayRenderer::new` (buffer creation) and dropped at the end
        // of this scope; nothing reachable from `redraw` holds a `Bundle`.
        let overlay = match radar_workstation::overlay::bundled() {
            Some(bundle) => {
                let (projected, events) = radar_workstation::overlay::project(bundle, self.site);
                for event in events {
                    self.state.report(event);
                }
                let renderer = OverlayRenderer::new(&gpu.device, gpu.config.format, &projected, self.site);
                eprintln!(
                    "[radar-workstation] overlay: {} vertices, {} indices, {} labels, {} GPU bytes",
                    projected.vertices.len(),
                    projected.indices.len(),
                    projected.labels.len(),
                    renderer.buffer_bytes(),
                );
                Some(renderer)
            }
            None => {
                self.state.report(Event::OverlayBundleInvalid {
                    reason: "compiled-in bundle failed structural validation",
                });
                None
            }
        };

        self.window = Some(window.clone());
        self.gpu = Some(gpu);
        self.egui_state = Some(egui_state);
        self.egui_renderer = Some(egui_renderer);
        self.radar = Some(radar);
        self.reference = Some(reference);
        self.overlay = overlay;
        window.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // egui gets first refusal on every event.
        if let (Some(state), Some(window)) = (self.egui_state.as_mut(), self.window.clone()) {
            let response = state.on_window_event(&window, &event);
            if response.repaint {
                window.request_redraw();
            }
            if response.consumed {
                return;
            }
        }

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                let old = self.viewport();
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                }
                view::on_resize(&mut self.view, old, (size.width as f32, size.height as f32));
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event: key_event, .. } => {
                if key_event.state != ElementState::Pressed {
                    return;
                }
                let ctrl = self
                    .egui_ctx
                    .input(|i| i.modifiers.ctrl);
                let action = match key_event.physical_key {
                    PhysicalKey::Code(code) => input::action_for_key(code, ctrl),
                    _ => None,
                }
                .or_else(|| match &key_event.logical_key {
                    Key::Character(s) => input::action_for_char(s.as_str()),
                    _ => None,
                });
                if let Some(action) = action {
                    self.apply_action(action, event_loop);
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let (Some(anchor), true) = (self.drag_anchor, self.cursor_pos.is_some()) {
                    let dx = (position.x - anchor.0) as f32;
                    let dy = (position.y - anchor.1) as f32;
                    view::pan_by_pixels(&mut self.view, -dx, -dy);
                    self.drag_anchor = Some((position.x, position.y));
                }
                self.cursor_pos = Some(position);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_pos = None;
                self.drag_anchor = None;
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.drag_anchor = match state {
                    ElementState::Pressed => self.cursor_pos.map(|p| (p.x, p.y)),
                    ElementState::Released => None,
                };
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let scroll = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as f64,
                    MouseScrollDelta::PixelDelta(p) => p.y / 40.0,
                };
                if scroll.abs() > f64::EPSILON {
                    let vp = self.viewport();
                    let (cx, cy) = self.cursor_pos.map(|p| (p.x as f32, p.y as f32)).unwrap_or((vp.0 / 2.0, vp.1 / 2.0));
                    let factor = if scroll > 0.0 { input::ZOOM_IN_FACTOR } else { input::ZOOM_OUT_FACTOR };
                    view::zoom_about(&mut self.view, cx, cy, factor, vp);
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Idle tick: request a redraw when the data revision moved or the
        // time-derived chrome text (data age) changed since the last frame —
        // this is what keeps the "updated N s ago" readout live without a
        // signalling path from the applier (stage-4-first-pixels.md §3.3, §5).
        let snapshot = self.state.snapshot();
        let age_text = self.chrome_age_text(&snapshot);
        let revision_changed = self.last_drawn_revision != Some(snapshot.revision)
            || self.labels_cache_key.is_some_and(|k| k.obs_revision != snapshot.obs.revision);
        let now = Instant::now();
        // While playing, the step is due: one redraw per frame step (stage-6a-part-c-timeline.md D-11).
        let play_step_due = self.play_deadline.is_some_and(|d| d <= now);
        if revision_changed || age_text != self.last_chrome_text || play_step_due {
            self.last_chrome_text = age_text;
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
        // `next_deadline` is refreshed at the end of each frame (honouring
        // egui's own repaint request when sooner). If it has already passed
        // — no frame ran this cycle — fall back to the 2 Hz idle tick rather
        // than spinning.
        if self.next_deadline <= now {
            self.next_deadline = now + IDLE_TICK;
        }
        let play_deadline = self.play_deadline.filter(|d| *d > now);
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake_at(self.next_deadline, play_deadline)));
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use radar_workstation::assembly::AssemblyEvent;
    use radar_workstation::compute::cut::cut_key;
    use radar_workstation::compute::{DisplayProduct, StateUpdate};
    use radar_workstation::ingest::s3_poll::IngestStatus;
    use radar_workstation::state::{AppState, VolumeSummary};

    use super::labels;
    use super::test_support::{grid, volume};
    use super::timeline::{self, Mode, Timeline};
    use super::view::ViewState;

    fn sweep_gridded(el: u8, cut_deg: f32, scan_time_ms: u32, vcp_number: u16) -> StateUpdate {
        StateUpdate::SweepGridded {
            elevation_number: el,
            elevation_deg: cut_deg + 0.02,
            cut_deg,
            volume: volume(scan_time_ms),
            vcp_number,
            grids: vec![grid(DisplayProduct::Reflectivity, el, cut_deg)],
        }
    }

    /// A representative sequence of state updates: sweeps, derived
    /// products, a completed volume, a second volume, a VCP change that
    /// drops the elevation set, and an informational event.
    fn state_updates() -> Vec<StateUpdate> {
        let mut updates: Vec<StateUpdate> =
            [(1u8, 0.5f32), (2, 0.9), (3, 1.3), (6, 3.1)].iter().map(|&(el, cut)| sweep_gridded(el, cut, 1, 35)).collect();
        updates.push(StateUpdate::DerivedComputed {
            volume: volume(1),
            vcp_number: 35,
            grids: vec![grid(DisplayProduct::EchoTops, 0, 0.0)],
        });
        updates.push(StateUpdate::VolumeClosed {
            summary: VolumeSummary {
                volume: volume(1),
                vcp_number: 35,
                status: nexrad_decoder::VolumeStatus::Complete,
                latitude: 38.8,
                longitude: -75.4,
                site_amsl_m: 15,
            },
        });
        updates.push(sweep_gridded(1, 0.5, 2, 35));
        updates.push(sweep_gridded(1, 0.5, 3, 212));
        updates.push(StateUpdate::Info(AssemblyEvent::MissingStartChunk));
        updates
    }

    /// One of each kind of obs update, cycling.
    fn obs_update(n: usize) -> radar_workstation::obs::ObsUpdate {
        use radar_workstation::obs::{ObsUpdate, PlacedStation, StationId};
        let station = PlacedStation {
            id: StationId::parse("KDOV").unwrap(),
            name: "DOVER".into(),
            rank: 1,
            world: [20_000.0, -30_000.0],
            range_m: 36_000.0,
            north_rad: 0.0,
        };
        match n % 4 {
            0 => ObsUpdate::Stations { stations: vec![station].into(), info: Default::default() },
            1 => ObsUpdate::Reports {
                reports: vec![radar_workstation::obs::metar::decode("METAR KDOV 280055Z 23011KT CLR", 1_795_829_400).unwrap()],
                undecodable: 0,
                undecodable_sample: None,
                skipped_tokens: 0,
                evict_before_unix: 0,
                at: Instant::now(),
            },
            2 => ObsUpdate::Failed { reason: "HTTP error status: 503".into() },
            _ => ObsUpdate::Unchanged { at: Instant::now() },
        }
    }

    /// FR-NI-4 / stage-4-first-pixels.md S4-g, stage-6a-part-c-timeline.md D-12: no sequence of state updates can move
    /// the view — in any timeline mode. The guarantee is structural
    /// (`timeline::resolve` takes `&Timeline`; nothing wires `ViewState` to
    /// `AppState`), and this test is the boundary marker for the next
    /// contributor. The playback clock (`tick`) is the one non-input writer
    /// and is deliberately not run here. Extended per stage-5-map-underlays.md §9.4 (ADR-0028 §5):
    /// the same guarantee for the label declutter pass.
    #[test]
    fn view_state_is_unchanged_by_any_sequence_of_state_updates() {
        let modes = [
            Mode::Live,
            Mode::Paused(volume(1)),
            Mode::Playing { at: volume(2), next_step: Instant::now() + Duration::from_secs(1) },
        ];
        for mode in modes {
            let (_status, reader) = radar_workstation::rt::watch(IngestStatus::default());
            let state = AppState::new(
                radar_workstation::sites::by_id("KDOX").unwrap(),
                reader,
                radar_workstation::state::RetentionPolicy::default(),
            );

            let tl = Timeline { mode, ..Timeline::new(6, Duration::from_millis(250), Duration::from_millis(1500)) };
            let mut view = ViewState::initial((1280.0, 800.0), DisplayProduct::Reflectivity, tl);
            super::view::pan_by_pixels(&mut view, 137.0, -88.0);
            super::view::zoom_about(&mut view, 400.0, 300.0, 0.37, (1280.0, 800.0));
            view.product = DisplayProduct::Velocity;
            view.cut = Some(cut_key(3.1));
            view.show_reference = false;
            let before = view;

            let candidates = [
                labels::LabelCandidate::text([0.0, 0.0], "KDOX"),
                labels::LabelCandidate::plot([20_000.0, -30_000.0], 0, (-44.0, -16.0), (76.0, 32.0)),
                labels::LabelCandidate::text([40_000.0, 15_000.0], "Dover"),
            ];
            let avail = [0.0, 0.0, 1280.0, 780.0];
            let labels_before = labels::select(&candidates, &before, (1280.0, 800.0), avail);

            // Radar updates interleaved with surface-observation updates
            // (FR-NI-4): neither may move the view.
            for (n, update) in state_updates().into_iter().enumerate() {
                state.apply_event(update, Instant::now());
                state.apply_obs(obs_update(n));
                // What every redraw does with each new snapshot.
                let snapshot = state.snapshot();
                let resolved = timeline::resolve(&view.timeline, view.product, view.cut, &snapshot);
                let _ = super::obs::current_plots(&snapshot.obs, super::obs_time(&resolved, 1_795_829_400));
            }

            assert_eq!(view, before, "{mode:?}: no state update may perturb ViewState");
            let labels_after = labels::select(&candidates, &view, (1280.0, 800.0), avail);
            assert_eq!(labels_after, labels_before, "{mode:?}: no state update may perturb the placed-label set");
        }
    }

    #[test]
    fn a_stopped_timeline_wakes_exactly_as_before() {
        let next = Instant::now() + Duration::from_millis(500);
        assert_eq!(super::wake_at(next, None), next, "no playback deadline: idle pacing is unchanged (FR-TL-9)");
        let sooner = Instant::now() + Duration::from_millis(250);
        assert_eq!(super::wake_at(next, Some(sooner)), sooner, "playing: wake for the next frame step");
        let later = next + Duration::from_secs(1);
        assert_eq!(super::wake_at(next, Some(later)), next);
    }
}
