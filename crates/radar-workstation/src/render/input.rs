//! winit key/pointer events → intent (stage-4-first-pixels.md S4-W4 §7.2). The key map is a pure
//! function over `winit::keyboard::KeyCode` so it is unit-testable without a
//! window or an event loop. `render::mod` translates each [`Action`] into a
//! `view`/selection change and a redraw request.
//!
//! Bindings follow GR2Analyst where it has a convention: `PageUp`/`PageDown`
//! for tilt, arrows for pan. Do not swap them.
//!
//! **Timeline keys are ours, not GR2Analyst's** (ADR-0031, stage-6a-part-c-timeline.md D-6).
//! No GR2Analyst timeline keyboard convention is recorded in this
//! repository — its loop controls are toolbar buttons — so `Space`, `[`
//! `]`, `End`, `,` `.` were chosen for not colliding with the map keys and
//! for mnemonic (`End` pairs with `Home`). `Shift+[`/`]` cannot carry a
//! second meaning: [`action_for_key`] matches the physical key first.

use winit::keyboard::KeyCode;

use radar_workstation::compute::DisplayProduct;

/// One viewport-relative pan step per key press (stage-4-first-pixels.md §7.2: "one-eighth viewport
/// per press").
pub const PAN_STEP_FRACTION: f32 = 0.125;
/// Zoom-in / zoom-out multipliers applied to `m_per_px` per key press or
/// wheel notch.
pub const ZOOM_IN_FACTOR: f64 = 0.8;
pub const ZOOM_OUT_FACTOR: f64 = 1.25;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    SelectProduct(DisplayProduct),
    /// Next / previous elevation among those present, in angle order (stage-4-first-pixels.md §3.8:
    /// the selection is never silently rewritten — if the target tilt is
    /// absent the status bar says so).
    ElevationUp,
    ElevationDown,
    /// Pan the camera by a fraction of the viewport in each axis; `+fx` is
    /// east, `+fy` is south (screen-down).
    Pan { fx: f32, fy: f32 },
    ZoomIn,
    ZoomOut,
    ResetView,
    ToggleReference,
    /// Layer 6 (primary roads), FR-DR-3 as amended by ADR-0032 (stage-5-map-underlays.md S5-f).
    ToggleHighways,
    /// Layer 7 (surface observations) display, ADR-0035 §2.
    ToggleObs,
    ToggleHelp,
    Quit,
    // --- timeline (ADR-0031, stage-6a-part-c-timeline.md D-6) ---
    /// Play / pause the loop.
    PlayPause,
    /// One frame back / forward; stops playback; forward past newest → Live.
    StepBackward,
    StepForward,
    JumpToLive,
    /// Loop one frame shorter / longer (2..=64).
    LoopShorter,
    LoopLonger,
}

/// Map a physical key (plus whether Ctrl is held) to an [`Action`]. `None`
/// for keys this stage does not bind.
pub fn action_for_key(code: KeyCode, ctrl: bool) -> Option<Action> {
    if ctrl {
        return match code {
            KeyCode::KeyQ => Some(Action::Quit),
            _ => None,
        };
    }
    let product_by_index = |i: usize| DisplayProduct::ALL.get(i).copied().map(Action::SelectProduct);
    match code {
        KeyCode::Digit1 => product_by_index(0),
        KeyCode::Digit2 => product_by_index(1),
        KeyCode::Digit3 => product_by_index(2),
        KeyCode::Digit4 => product_by_index(3),
        KeyCode::Digit5 => product_by_index(4),
        KeyCode::Digit6 => product_by_index(5),
        KeyCode::Digit7 => product_by_index(6),
        KeyCode::PageUp => Some(Action::ElevationUp),
        KeyCode::PageDown => Some(Action::ElevationDown),
        KeyCode::ArrowLeft => Some(Action::Pan { fx: -PAN_STEP_FRACTION, fy: 0.0 }),
        KeyCode::ArrowRight => Some(Action::Pan { fx: PAN_STEP_FRACTION, fy: 0.0 }),
        KeyCode::ArrowUp => Some(Action::Pan { fx: 0.0, fy: -PAN_STEP_FRACTION }),
        KeyCode::ArrowDown => Some(Action::Pan { fx: 0.0, fy: PAN_STEP_FRACTION }),
        KeyCode::Equal | KeyCode::NumpadAdd => Some(Action::ZoomIn),
        KeyCode::Minus | KeyCode::NumpadSubtract => Some(Action::ZoomOut),
        KeyCode::Home => Some(Action::ResetView),
        KeyCode::KeyR => Some(Action::ToggleReference),
        KeyCode::KeyH => Some(Action::ToggleHighways),
        KeyCode::KeyO => Some(Action::ToggleObs),
        KeyCode::F1 => Some(Action::ToggleHelp),
        KeyCode::Space => Some(Action::PlayPause),
        KeyCode::BracketLeft => Some(Action::StepBackward),
        KeyCode::BracketRight => Some(Action::StepForward),
        KeyCode::End => Some(Action::JumpToLive),
        KeyCode::Comma => Some(Action::LoopShorter),
        KeyCode::Period => Some(Action::LoopLonger),
        _ => None,
    }
}

/// A typed character (winit `Key::Character`) → [`Action`], for the bindings
/// that are more naturally a glyph than a physical key: `?` for help, `+`
/// for zoom-in on keyboards where it is not an unshifted `Equal`.
pub fn action_for_char(s: &str) -> Option<Action> {
    match s {
        "?" => Some(Action::ToggleHelp),
        "+" => Some(Action::ZoomIn),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_one_through_seven_select_products_in_display_order() {
        assert_eq!(action_for_key(KeyCode::Digit1, false), Some(Action::SelectProduct(DisplayProduct::Reflectivity)));
        assert_eq!(action_for_key(KeyCode::Digit2, false), Some(Action::SelectProduct(DisplayProduct::Velocity)));
        assert_eq!(action_for_key(KeyCode::Digit6, false), Some(Action::SelectProduct(DisplayProduct::EchoTops)));
        assert_eq!(action_for_key(KeyCode::Digit7, false), Some(Action::SelectProduct(DisplayProduct::Vil)));
    }

    #[test]
    fn page_keys_change_tilt_and_arrows_pan() {
        assert_eq!(action_for_key(KeyCode::PageUp, false), Some(Action::ElevationUp));
        assert_eq!(action_for_key(KeyCode::PageDown, false), Some(Action::ElevationDown));
        assert!(matches!(action_for_key(KeyCode::ArrowLeft, false), Some(Action::Pan { fx, .. }) if fx < 0.0));
        assert!(matches!(action_for_key(KeyCode::ArrowDown, false), Some(Action::Pan { fy, .. }) if fy > 0.0));
    }

    #[test]
    fn zoom_reset_toggle_and_quit_bindings() {
        assert_eq!(action_for_key(KeyCode::Equal, false), Some(Action::ZoomIn));
        assert_eq!(action_for_key(KeyCode::Minus, false), Some(Action::ZoomOut));
        assert_eq!(action_for_key(KeyCode::Home, false), Some(Action::ResetView));
        assert_eq!(action_for_key(KeyCode::KeyR, false), Some(Action::ToggleReference));
        assert_eq!(action_for_key(KeyCode::KeyH, false), Some(Action::ToggleHighways));
        assert_eq!(action_for_key(KeyCode::F1, false), Some(Action::ToggleHelp));
        assert_eq!(action_for_char("?"), Some(Action::ToggleHelp));
    }

    #[test]
    fn o_toggles_surface_observations_and_ctrl_suppresses_it() {
        assert_eq!(action_for_key(KeyCode::KeyO, false), Some(Action::ToggleObs));
        assert_eq!(action_for_key(KeyCode::KeyO, true), None);
    }

    #[test]
    fn timeline_bindings() {
        assert_eq!(action_for_key(KeyCode::Space, false), Some(Action::PlayPause));
        assert_eq!(action_for_key(KeyCode::BracketLeft, false), Some(Action::StepBackward));
        assert_eq!(action_for_key(KeyCode::BracketRight, false), Some(Action::StepForward));
        assert_eq!(action_for_key(KeyCode::End, false), Some(Action::JumpToLive));
        assert_eq!(action_for_key(KeyCode::Comma, false), Some(Action::LoopShorter));
        assert_eq!(action_for_key(KeyCode::Period, false), Some(Action::LoopLonger));
        assert_eq!(action_for_key(KeyCode::Space, true), None, "Ctrl suppresses timeline keys too");
    }

    #[test]
    fn quit_requires_ctrl() {
        assert_eq!(action_for_key(KeyCode::KeyQ, false), None);
        assert_eq!(action_for_key(KeyCode::KeyQ, true), Some(Action::Quit));
    }

    #[test]
    fn ctrl_suppresses_ordinary_bindings() {
        assert_eq!(action_for_key(KeyCode::Digit1, true), None);
        assert_eq!(action_for_key(KeyCode::ArrowLeft, true), None);
    }

    #[test]
    fn unbound_keys_map_to_nothing() {
        assert_eq!(action_for_key(KeyCode::KeyZ, false), None);
        assert_eq!(action_for_key(KeyCode::Digit8, false), None);
    }
}
