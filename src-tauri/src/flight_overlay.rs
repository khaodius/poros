//! The see-through window above every other that flying files cross the desktop in, while a pane
//! is dragged out past the edge of the window it is in, which cannot draw outside itself. The
//! pointer goes through it. Windows hand it what they have in flight; it covers the screens those
//! flights cross, shows once its page has drawn them, and hides once no window has any.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder,
};

use crate::desktop;

pub const FLIGHT_OVERLAY_WINDOW: &str = "flight-overlay";
/// Mirrored in `src/lib/ipc.ts`. Gives the overlay's page what a window has in flight.
pub const FLIGHT_OVERLAY_EVENT: &str = "poros://flight-overlay";
/// Mirrored in `src/lib/ipc.ts`. Tells a window the overlay shows its drawings up to the
/// generation sent with it.
pub const FLIGHT_OVERLAY_SHOWN_EVENT: &str = "poros://flight-overlay-shown";

/// A part of the screen, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRegion {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenRegion {
    fn right(self) -> i64 {
        i64::from(self.left) + i64::from(self.width)
    }

    fn bottom(self) -> i64 {
        i64::from(self.top) + i64::from(self.height)
    }

    /// The smallest region holding both.
    pub fn union(self, other: Self) -> Self {
        let left = self.left.min(other.left);
        let top = self.top.min(other.top);
        let width = self.right().max(other.right()) - i64::from(left);
        let height = self.bottom().max(other.bottom()) - i64::from(top);
        Self {
            left,
            top,
            width: u32::try_from(width).unwrap_or(u32::MAX),
            height: u32::try_from(height).unwrap_or(u32::MAX),
        }
    }
}

/// What the page is told of a window's drawing: `None` once the window takes its flights back.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OverlayUpdate<'a> {
    owner: &'a str,
    drawing: Option<&'a serde_json::Value>,
    region: Option<ScreenRegion>,
}

/// What the page finds as it loads.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayStart {
    region: Option<ScreenRegion>,
    drawings: Vec<OwnedDrawing>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OwnedDrawing {
    owner: String,
    drawing: serde_json::Value,
}

/// A window's flights, which only its page reads, and the screens they cross.
struct Handed {
    drawing: serde_json::Value,
    region: ScreenRegion,
}

#[derive(Default)]
struct OverlayState {
    /// What each window has handed over, by its label.
    handed: BTreeMap<String, Handed>,
    /// The page has loaded and listens for drawings.
    ready: bool,
    /// The window is showing; it shows once its page has drawn what it was handed.
    visible: bool,
    /// The part of the screen the window covers, while it has anything to draw.
    placed: Option<ScreenRegion>,
    /// How far in from the window's outer corner its page starts.
    inset: PhysicalPosition<i32>,
}

pub struct FlightOverlay {
    state: Mutex<OverlayState>,
    /// The system can place windows and see through them. An overlay that could not be seen
    /// through would hide the screen behind it.
    available: bool,
}

impl Default for FlightOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl FlightOverlay {
    pub fn new() -> Self {
        Self {
            state: Mutex::default(),
            available: desktop::can_place_windows() && desktop::can_see_through_windows(),
        }
    }

    pub fn available(&self) -> bool {
        self.available
    }

    /// Opens the overlay hidden and empty, so its page has loaded by the time flights are first
    /// handed over.
    pub fn prepare(&self, app: &AppHandle) -> tauri::Result<()> {
        if !self.available || app.get_webview_window(FLIGHT_OVERLAY_WINDOW).is_some() {
            return Ok(());
        }
        let mut state = self.state.lock().unwrap();
        let corner = PhysicalPosition::new(0, 0);
        let (_, inset) = open_overlay(app, corner, LogicalSize::new(64.0, 64.0))?;
        state.ready = false;
        state.visible = false;
        state.inset = inset;
        Ok(())
    }

    /// Takes what `owner` has in flight, to draw over `region`; `None` takes its flights back.
    /// Moves the overlay over the screens every window's flights cross, and hides it once no
    /// window has any.
    pub fn update(
        &self,
        app: &AppHandle,
        owner: &str,
        drawing: Option<serde_json::Value>,
        region: Option<ScreenRegion>,
    ) -> tauri::Result<()> {
        if !self.available {
            return Ok(());
        }
        let mut state = self.state.lock().unwrap();
        match drawing.zip(region) {
            Some((drawing, region)) => {
                state
                    .handed
                    .insert(owner.to_owned(), Handed { drawing, region });
            }
            None => {
                if state.handed.remove(owner).is_none() {
                    return Ok(());
                }
            }
        }
        let covered = state
            .handed
            .values()
            .map(|handed| handed.region)
            .reduce(ScreenRegion::union);
        let window = match app.get_webview_window(FLIGHT_OVERLAY_WINDOW) {
            Some(window) => window,
            None => {
                let Some(covered) = covered else {
                    return Ok(());
                };
                let corner = PhysicalPosition::new(covered.left, covered.top);
                let scale = app
                    .monitor_from_point(covered.left.into(), covered.top.into())
                    .ok()
                    .flatten()
                    .map_or(1.0, |monitor| monitor.scale_factor());
                let size = PhysicalSize::new(covered.width, covered.height).to_logical(scale);
                let (window, inset) = open_overlay(app, corner, size)?;
                state.ready = false;
                state.visible = false;
                state.inset = inset;
                window
            }
        };
        let Some(covered) = covered else {
            state.placed = None;
            if state.visible {
                state.visible = false;
                desktop::hide_window(&window)?;
            }
            return tell_page(&window, &state, owner);
        };
        if state.placed != Some(covered) {
            place(&window, covered, state.inset)?;
            state.placed = Some(covered);
        }
        tell_page(&window, &state, owner)
    }

    /// Marks the page ready and returns what it should draw, if anything.
    pub fn ready(&self) -> OverlayStart {
        let mut state = self.state.lock().unwrap();
        state.ready = true;
        OverlayStart {
            region: state.placed,
            drawings: state
                .handed
                .iter()
                .map(|(owner, handed)| OwnedDrawing {
                    owner: owner.clone(),
                    drawing: handed.drawing.clone(),
                })
                .collect(),
        }
    }

    /// Shows the overlay once its page has drawn, unless every window took its flights back
    /// meanwhile, and tells each window up to which of its drawings it shows.
    pub fn reveal(
        &self,
        window: &WebviewWindow,
        drawn: BTreeMap<String, u64>,
    ) -> tauri::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.handed.is_empty() {
            return Ok(());
        }
        if !state.visible {
            state.visible = true;
            desktop::show_without_focus(window)?;
        }
        for (owner, generation) in drawn {
            if state.handed.contains_key(&owner) {
                window.emit_to(owner.as_str(), FLIGHT_OVERLAY_SHOWN_EVENT, generation)?;
            }
        }
        Ok(())
    }

    /// Puts the overlay back above the drag preview, which goes on top as it follows the pane,
    /// so files land on the pane rather than behind it.
    pub fn raise(&self, app: &AppHandle) -> tauri::Result<()> {
        let state = self.state.lock().unwrap();
        if !state.visible {
            return Ok(());
        }
        match app.get_webview_window(FLIGHT_OVERLAY_WINDOW) {
            Some(window) => desktop::raise_without_focus(&window),
            None => Ok(()),
        }
    }
}

/// Passes the page what `owner` has handed over now, once the page listens.
fn tell_page(window: &WebviewWindow, state: &OverlayState, owner: &str) -> tauri::Result<()> {
    if !state.ready {
        return Ok(());
    }
    let update = OverlayUpdate {
        owner,
        drawing: state.handed.get(owner).map(|handed| &handed.drawing),
        region: state.placed,
    };
    window.emit_to(FLIGHT_OVERLAY_WINDOW, FLIGHT_OVERLAY_EVENT, update)
}

/// Moves the overlay so its page covers `region` exactly. In physical pixels throughout, as the
/// region can span screens scaled differently, where logical sizes mean different things.
fn place(
    window: &WebviewWindow,
    region: ScreenRegion,
    inset: PhysicalPosition<i32>,
) -> tauri::Result<()> {
    window.set_position(PhysicalPosition::new(
        region.left - inset.x,
        region.top - inset.y,
    ))?;
    window.set_size(PhysicalSize::new(region.width, region.height))
}

/// Opens the overlay hidden, and returns it with how far in from its outer corner its page
/// starts. It never takes focus, which would end a drag, lets the pointer through to the windows
/// under it, and stays above them; the system draws no frame, corners or shadow around it.
fn open_overlay(
    app: &AppHandle,
    corner: PhysicalPosition<i32>,
    size: LogicalSize<f64>,
) -> tauri::Result<(WebviewWindow, PhysicalPosition<i32>)> {
    let opening = desktop::opening_corner(app, corner);
    let window = WebviewWindowBuilder::new(
        app,
        FLIGHT_OVERLAY_WINDOW,
        WebviewUrl::App("index.html".into()),
    )
    .title("Poros")
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .skip_taskbar(true)
    .always_on_top(true)
    .focused(false)
    .focusable(false)
    .visible(false)
    .inner_size(size.width, size.height)
    .position(opening.x, opening.y)
    .build()?;
    desktop::undecorate(&window)?;
    window.set_ignore_cursor_events(true)?;
    let inset = desktop::content_inset(&window)?;
    Ok((window, inset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_holds_both_regions() {
        let left = ScreenRegion {
            left: -1920,
            top: 0,
            width: 1920,
            height: 1040,
        };
        let right = ScreenRegion {
            left: 0,
            top: -200,
            width: 2560,
            height: 1400,
        };
        assert_eq!(
            left.union(right),
            ScreenRegion {
                left: -1920,
                top: -200,
                width: 4480,
                height: 1400,
            }
        );
        assert_eq!(left.union(left), left);
    }
}
