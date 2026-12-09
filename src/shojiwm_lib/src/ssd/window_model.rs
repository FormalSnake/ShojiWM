use serde::Serialize;
use smithay::{
    desktop::{LayerSurface, Window, layer_map_for_output},
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    wayland::{
        compositor::with_states,
        shell::wlr_layer::{
            Anchor as WlrAnchor, ExclusiveZone as WlrExclusiveZone,
            KeyboardInteractivity as WlrKeyboardInteractivity, Layer as WlrLayer,
        },
        shell::xdg::{SurfaceCachedState, XdgToplevelSurfaceData},
    },
    xwayland::xwm::WmWindowType,
};

use super::DecorationInteractionSnapshot;
use crate::state::ShojiWM;

/// Rust-side snapshot that mirrors the TypeScript `WaylandWindow` view.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaylandWindowSnapshot {
    pub id: String,
    pub title: String,
    pub app_id: Option<String>,
    pub position: WindowPositionSnapshot,
    pub rect: WindowPositionSnapshot,
    pub is_focused: bool,
    pub is_floating: bool,
    pub is_maximized: bool,
    pub is_fullscreen: bool,
    pub is_xwayland: bool,
    pub decoration: WindowDecorationStateSnapshot,
    pub size_constraints: WindowSizeConstraintsSnapshot,
    pub is_resizable: bool,
    pub is_transient: bool,
    /// Hyprland's `suggestsFloat`: a parent or a fixed size, and for an X11
    /// window also a float window type, `_NET_WM_STATE_MODAL`,
    /// `WM_TRANSIENT_FOR` or a dialog `WM_WINDOW_ROLE`. See
    /// `xdg_suggests_float` and `x11_suggests_float`.
    pub suggests_float: bool,
    pub parent_id: Option<String>,
    pub icon: Option<WindowIconSnapshot>,
    pub interaction: DecorationInteractionSnapshot,
    /// The output whose frames drive this window's runtime work (see
    /// `primary_output_name_for_window`); `None` when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_name: Option<String>,
    /// What plasmashell asked for this window through `org_kde_plasma_surface`
    /// (role, position); `None` for a window without a plasma surface.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plasma: Option<crate::protocols::plasma_shell::PlasmaSurfaceSnapshot>,
    /// The window's taskbar entry in global logical coordinates, from KDE's
    /// `org_kde_plasma_window.set_minimized_geometry`; `None` when no taskbar
    /// set one. A config's minimize animation can fly the window there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimized_geometry: Option<WindowPositionSnapshot>,
    /// The window's `identifier` on `ext-foreign-toplevel-list-v1`, which
    /// taskbars and capture clients (`ext-image-capture-source-v1`) key it
    /// by; `None` until the window is mapped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreign_toplevel_id: Option<String>,
    /// The tag the client gave the window with `xdg-toplevel-tag-v1`, such as
    /// "main window" or "settings": untranslated and stable across restarts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// What the client says it shows, from `wp-content-type-v1`; `None` when it
    /// said nothing or `none`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<WindowContentType>,
    /// The window's surface holds an active `keyboard-shortcuts-inhibit-v1`
    /// inhibitor: while it has the keyboard, the client asks for every key,
    /// the compositor's shortcuts included.
    pub shortcuts_inhibited: bool,
    /// What an X11 window's state and size hints say of how it wants to be
    /// kept; `None` for a Wayland window, which has no way to say it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x11: Option<X11WindowStateSnapshot>,
    /// The process behind the window's client, from its socket credentials
    /// (`_NET_WM_PID` for an X11 window on Xwayland); `None` when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    /// The GPU that allocated the buffer the window shows now (`intel`, `nvidia`, `amd`,
    /// `unknown`); `None` for shared memory or no buffer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buffer_gpu: Option<&'static str>,
    /// What the compositor made of the window's client when it connected.
    /// `None` for a client it keeps no record of, as Xwayland under the
    /// in-process X11 window manager.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_gpu: Option<crate::client_gpu::WindowClientGpu>,
}

/// `_NET_WM_STATE` and `WM_NORMAL_HINTS` of an X11 window, as far as they say
/// where it wants to be: a player kept over the other windows, on every
/// desktop, at one aspect ratio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct X11WindowStateSnapshot {
    /// `_NET_WM_STATE_ABOVE`.
    pub above: bool,
    /// `_NET_WM_STATE_STICKY`.
    pub sticky: bool,
    /// Width over height, where the size hints give one aspect ratio as both
    /// the least and the most.
    pub aspect: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowDecorationModeSnapshot {
    Client,
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowDecorationProtocolSnapshot {
    XdgDecorationV1,
    KdeServerDecoration,
    Xwayland,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowDecorationPolicyReasonSnapshot {
    Initial,
    ClientRequest,
    ClientUnset,
    MetadataChanged,
    Reload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowDecorationStateSnapshot {
    pub protocol: WindowDecorationProtocolSnapshot,
    pub client_preference: Option<WindowDecorationModeSnapshot>,
    pub configured_mode: WindowDecorationModeSnapshot,
    pub mode: WindowDecorationModeSnapshot,
}

impl Default for WindowDecorationStateSnapshot {
    fn default() -> Self {
        Self {
            protocol: WindowDecorationProtocolSnapshot::None,
            client_preference: None,
            configured_mode: WindowDecorationModeSnapshot::Server,
            mode: WindowDecorationModeSnapshot::Server,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowDecorationPolicyContextSnapshot {
    pub protocol: WindowDecorationProtocolSnapshot,
    pub client_preference: Option<WindowDecorationModeSnapshot>,
    pub can_negotiate: bool,
    pub reason: WindowDecorationPolicyReasonSnapshot,
}

/// The process behind a client that bound the legacy KDE decoration manager,
/// before it has any window: the manager's default mode is decided per
/// client, from this.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowDecorationClientSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    /// `/proc/<pid>/exe`, when readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    /// `/proc/<pid>/cmdline`, split into its arguments.
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowDecorationDecisionSnapshot {
    pub mode: WindowDecorationModeSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSizeSnapshot {
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WindowSizeConstraintsSnapshot {
    pub min: Option<WindowSizeSnapshot>,
    pub max: Option<WindowSizeSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowIconSnapshot {
    pub name: Option<String>,
    pub bytes: Option<Vec<u8>>,
}

/// A logical-space rect handed to config code.
///
/// Deliberately `f64`: while a mapped window's own geometry is quantized to
/// whole logical pixels, the rect reported during a drag is derived from the
/// pointer, which moves in fractions of one. Rounding it here used to pin
/// dragged windows to the integer logical grid — a 1.5 or 1.8 physical pixel
/// step depending on the output scale, coarser than the cursor's own 1 physical
/// pixel — so a drag visibly stepped and slipped against the cursor. The
/// fraction now survives into `ManagedWindowRectSnapshot`, whose remainder
/// `root_physical_origin_precise` applies as a rigid physical-pixel offset.
///
/// TypeScript sees no difference: its numbers are `f64` already, and JSON does
/// not distinguish `763` from `763.0`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WindowPositionSnapshot {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl From<super::LogicalRect> for WindowPositionSnapshot {
    fn from(rect: super::LogicalRect) -> Self {
        Self {
            x: rect.x as f64,
            y: rect.y as f64,
            width: rect.width as f64,
            height: rect.height as f64,
        }
    }
}

/// A logical-space point handed to config code. `f64` for the same reason as
/// [`WindowPositionSnapshot`]: this carries pointer positions and drag deltas.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowResizePointSnapshot {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PointerModifierStateSnapshot {
    #[serde(rename = "super")]
    pub logo: bool,
    pub alt: bool,
    pub ctrl: bool,
    pub shift: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PointerMovePointSnapshot {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PointerHitTargetSnapshot {
    None,
    Window {
        #[serde(rename = "windowId")]
        window_id: String,
    },
    Layer {
        #[serde(rename = "layerId")]
        layer_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PointerMoveEventSnapshot {
    pub position: PointerMovePointSnapshot,
    pub delta: PointerMovePointSnapshot,
    pub target: PointerHitTargetSnapshot,
    pub output_name: Option<String>,
    pub modifiers: PointerModifierStateSnapshot,
    pub timestamp: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GestureSwipeEventSnapshot {
    pub phase: GestureSwipePhaseSnapshot,
    pub fingers: u32,
    pub position: Option<PointerMovePointSnapshot>,
    pub delta_x: f64,
    pub delta_y: f64,
    pub total_x: f64,
    pub total_y: f64,
    pub velocity_x: f64,
    pub velocity_y: f64,
    pub output_name: Option<String>,
    pub device: Option<crate::runtime_input::RuntimeInputDeviceSnapshot>,
    pub timestamp: u64,
}

/// A touchpad pinch: `scale` is the fingers' spread relative to the start
/// (1 at the start, above 1 spreading), `rotation` the change in angle since
/// the last update in degrees, clockwise positive.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GesturePinchEventSnapshot {
    pub phase: GestureSwipePhaseSnapshot,
    pub fingers: u32,
    pub scale: f64,
    pub rotation: f64,
    pub delta_x: f64,
    pub delta_y: f64,
    pub position: Option<PointerMovePointSnapshot>,
    pub output_name: Option<String>,
    /// The window whose surface the pointer is over, none over a layer
    /// surface, a decoration or the bare desk.
    pub window_id: Option<String>,
    pub timestamp: u64,
}

/// One finger of a touchscreen touch: `id` tells the fingers of a touch
/// apart, `fingers` is how many are down after this event, and `taken` says
/// the config took the touch from the clients (`COMPOSITOR.input.takeTouch`).
/// A cancelled finger has no position.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TouchEventSnapshot {
    pub phase: TouchPhaseSnapshot,
    pub id: i32,
    pub position: Option<PointerMovePointSnapshot>,
    pub output_name: Option<String>,
    /// The window whose surface the finger is over, none over a layer
    /// surface, a decoration or the bare desk, and none once it has lifted.
    pub window_id: Option<String>,
    pub fingers: u32,
    pub taken: bool,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TouchPhaseSnapshot {
    Down,
    Motion,
    Up,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GestureSwipePhaseSnapshot {
    Begin,
    Update,
    End,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowResizeEdgesSnapshot {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowResizeSourceSnapshot {
    Ssd,
    Modifier,
    ClientCsd,
    Xwayland,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowResizePhaseSnapshot {
    Start,
    Update,
    End,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowResizeEventSnapshot {
    pub source: WindowResizeSourceSnapshot,
    pub phase: WindowResizePhaseSnapshot,
    pub edges: WindowResizeEdgesSnapshot,
    pub start_pointer: WindowResizePointSnapshot,
    pub current_pointer: WindowResizePointSnapshot,
    pub delta: WindowResizePointSnapshot,
    pub start_rect: WindowPositionSnapshot,
    pub current_rect: WindowPositionSnapshot,
    pub output_name: Option<String>,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowMoveSourceSnapshot {
    Ssd,
    Modifier,
    ClientCsd,
    Xwayland,
    /// The config started it (`window.beginMove()`).
    Config,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowMovePhaseSnapshot {
    Start,
    Update,
    End,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowMoveEventSnapshot {
    pub source: WindowMoveSourceSnapshot,
    pub phase: WindowMovePhaseSnapshot,
    pub start_pointer: WindowResizePointSnapshot,
    pub current_pointer: WindowResizePointSnapshot,
    pub delta: WindowResizePointSnapshot,
    pub start_rect: WindowPositionSnapshot,
    pub current_rect: WindowPositionSnapshot,
    pub output_name: Option<String>,
    pub modifiers: PointerModifierStateSnapshot,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowStateRequestSourceSnapshot {
    Api,
    ClientCsd,
    XdgActivation,
    Xwayland,
    Keybind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowActivateRequestSourceSnapshot {
    Api,
    XdgActivation,
    Xwayland,
    Keybind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowMaximizeRequestEventSnapshot {
    pub maximized: bool,
    pub source: WindowStateRequestSourceSnapshot,
    pub timestamp: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowMinimizeRequestEventSnapshot {
    pub minimized: bool,
    pub source: WindowStateRequestSourceSnapshot,
    pub timestamp: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowFullscreenRequestEventSnapshot {
    pub fullscreen: bool,
    /// Output the client asked to go fullscreen on (xdg_toplevel.set_fullscreen
    /// carries an optional wl_output). None lets the config pick.
    pub output_name: Option<String>,
    pub source: WindowStateRequestSourceSnapshot,
    pub timestamp: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowActivateRequestEventSnapshot {
    pub source: WindowActivateRequestSourceSnapshot,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWindowRectSnapshot {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWindowPointSnapshot {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(Default)]
pub enum ManagedWindowAnimationMode {
    #[default]
    Override,
    Add,
    Sub,
    Multiply,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[derive(Default)]
pub enum ManagedWindowAnimationEasingSnapshot {
    #[default]
    Linear,
    CubicBezier {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWindowRectAnimationSnapshot {
    #[serde(default)]
    pub from: Option<ManagedWindowRectSnapshot>,
    pub to: ManagedWindowRectSnapshot,
    pub duration: u64,
    #[serde(default)]
    pub easing: ManagedWindowAnimationEasingSnapshot,
    #[serde(default)]
    pub mode: ManagedWindowAnimationMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWindowPointAnimationSnapshot {
    #[serde(default)]
    pub from: Option<ManagedWindowPointSnapshot>,
    pub to: ManagedWindowPointSnapshot,
    pub duration: u64,
    #[serde(default)]
    pub easing: ManagedWindowAnimationEasingSnapshot,
    #[serde(default)]
    pub mode: ManagedWindowAnimationMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWindowScalarAnimationSnapshot {
    #[serde(default)]
    pub from: Option<f64>,
    pub to: f64,
    pub duration: u64,
    #[serde(default)]
    pub easing: ManagedWindowAnimationEasingSnapshot,
    #[serde(default)]
    pub mode: ManagedWindowAnimationMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWindowAnimationSnapshot {
    #[serde(default = "default_animation_channel")]
    pub channel: String,
    #[serde(default)]
    pub rect: Option<ManagedWindowRectAnimationSnapshot>,
    #[serde(default)]
    pub offset: Option<ManagedWindowPointAnimationSnapshot>,
    #[serde(default)]
    pub opacity: Option<ManagedWindowScalarAnimationSnapshot>,
}

fn default_animation_channel() -> String {
    "default".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaylandLayerSnapshot {
    pub id: String,
    pub namespace: Option<String>,
    pub layer: LayerKindSnapshot,
    pub output_name: String,
    pub position: LayerPositionSnapshot,
    pub anchor: LayerAnchorSnapshot,
    pub exclusive_zone: LayerExclusiveZoneSnapshot,
    pub exclusive_edge: Option<LayerEdgeSnapshot>,
    pub margin: LayerMarginSnapshot,
    pub keyboard_interactivity: KeyboardInteractivitySnapshot,
    pub desired_size: LayerDesiredSizeSnapshot,
    /// The process behind the layer surface's client, from its socket
    /// credentials; `None` when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    /// The blur region the client set through ext-background-effect, in the
    /// surface's own logical pixels and cut to its size; `None` when it never
    /// set one. An empty list is a client asking for no blur at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blur_region: Option<Vec<LayerPositionSnapshot>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerAnchorSnapshot {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum LayerExclusiveZoneSnapshot {
    /// Surface reserves `size` logical pixels along its anchored edge.
    Exclusive { size: u32 },
    /// Surface participates in exclusive-zone avoidance but reserves nothing.
    Neutral,
    /// Surface opts out — compositor may extend it to anchored edges.
    DontCare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LayerEdgeSnapshot {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LayerMarginSnapshot {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub left: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyboardInteractivitySnapshot {
    None,
    OnDemand,
    Exclusive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LayerDesiredSizeSnapshot {
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaylandOutputSnapshot {
    pub name: String,
    pub description: Option<String>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub connector: Option<String>,
    pub enabled: bool,
    pub resolution: Option<OutputModeSnapshot>,
    pub position: OutputPositionSnapshot,
    pub scale: f64,
    pub transform: OutputTransformSnapshot,
    pub available_modes: Vec<OutputModeSnapshot>,
    /// Subpixel layout currently advertised in `wl_output.geometry`.
    pub subpixel: OutputSubpixelSnapshot,
    /// Subpixel layout the kernel reported for the connector: what `subpixel`
    /// falls back to when the display config names none.
    pub detected_subpixel: OutputSubpixelSnapshot,
    /// EDID advertises HDR (CTA-861 static metadata). Can
    /// be used to check display capabilities.
    pub hdr_supported: bool,
    /// Link capability for HDMI connectors, so a config UI can tell which
    /// modes are actually reachable at a given bit depth. `None` for non-HDMI
    /// outputs and for sinks that publish no vendor block.
    pub hdmi: Option<HdmiLinkSnapshot>,
    pub vrr: OutputVrrState,
    pub scanout: OutputScanoutState,
    pub tearing: OutputTearingState,
}

/// What the HDMI sink says its link can carry.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HdmiLinkSnapshot {
    /// Inferred from what the sink advertises, e.g. "HDMI 2.0".
    pub standard: &'static str,
    /// Max TMDS character rate in kHz, when the sink states one.
    pub max_tmds_khz: Option<u32>,
    /// Total usable link bandwidth in Gbit/s.
    pub max_bandwidth_gbps: Option<f32>,
}

/// A panel's physical subpixel layout, spelled as the display config accepts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub enum OutputSubpixelSnapshot {
    #[default]
    #[serde(rename = "unknown")]
    Unknown,
    #[serde(rename = "none")]
    None,
    #[serde(rename = "horizontal-rgb")]
    HorizontalRgb,
    #[serde(rename = "horizontal-bgr")]
    HorizontalBgr,
    #[serde(rename = "vertical-rgb")]
    VerticalRgb,
    #[serde(rename = "vertical-bgr")]
    VerticalBgr,
}

/// Whether an output runs at a variable refresh rate and, when it does not,
/// why. Every reason but `Off` means the display config asked for VRR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum OutputVrrState {
    /// The display config leaves VRR off.
    #[default]
    Off,
    Active,
    /// The connector does not report `vrr_capable`, or the output is not a
    /// DRM one.
    NotCapable,
    /// The driver refused VRR on this mode: its test commit failed, or a
    /// frame with VRR was rejected and went out without it. Not tried again
    /// until the mode or the connector changes.
    Rejected,
    /// Switching VRR on this mode takes a modeset, which the compositor does
    /// not make for it. Left off until the mode or the connector changes.
    NeedsModeset,
}

/// Where the last frame of an output came from: a client buffer on a plane,
/// or, when the frame was composited, why. Only DRM outputs scan out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum OutputScanoutState {
    /// The fullscreen window's buffer is on the primary plane.
    Primary,
    /// The fullscreen window's buffer is on an overlay plane, with what is
    /// over it composited on the primary plane.
    Overlay,
    /// No window is committed fullscreen over the whole output.
    #[default]
    NoCandidate,
    /// A layer surface (a toast, a bar, an overlay) or a layer popup is over
    /// the fullscreen window.
    LayerSurface,
    /// The pointer is drawn into the frame instead of on the cursor plane.
    Cursor,
    /// Another window, or a popup of the fullscreen one, is over it.
    FloatingWindow,
    /// An effect, a clip, a composition node or the compositor's own overlay
    /// is drawn, or the window is not a bare surface.
    Effect,
    /// The output's frames go through a colour transform: the HDR10 encode
    /// pass or an ICC profile, or the window's content needs converting to
    /// the output's signal.
    ColorTransform,
    /// The buffer does not fill the output untransformed: its size, scale
    /// or rotation differs from the output's.
    Transform,
    /// The plane test refused the buffer's format or modifier, or the
    /// buffer is no dmabuf.
    FormatRefused,
    /// The output's `directScanout` setting is off, or the output has no
    /// planes of its own (headless, or shown from another GPU).
    Disabled,
    /// The window or one closing over it is animating, or its fullscreen
    /// state is not committed yet.
    Animation,
    /// The output is being captured from the composited frame.
    Capture,
    /// The session is locked.
    Locked,
}

impl OutputScanoutState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Primary | Self::Overlay)
    }
}

/// Whether an output's frames go out as async (tearing) page flips and,
/// when they do not, why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum OutputTearingState {
    Active,
    /// The driver offers no async page flips, or the output is not a DRM one.
    NotCapable,
    /// No fullscreen window to tear for; `scanout` says why.
    #[default]
    NoCandidate,
    /// The window neither asks for tearing (`wp_tearing_control`) nor has a
    /// rule allowing it.
    NotAllowed,
    /// The pointer is visible: an async flip may not move the cursor plane.
    CursorVisible,
    Locked,
    /// The output draws a composition of its own (an overview, a dim).
    Composition,
    Animation,
    /// The driver refused the last async flip, and the frame went out as a
    /// synced one. The next frame tries async again.
    Recovering,
}

impl From<smithay::output::Subpixel> for OutputSubpixelSnapshot {
    fn from(subpixel: smithay::output::Subpixel) -> Self {
        use smithay::output::Subpixel;
        match subpixel {
            Subpixel::Unknown => Self::Unknown,
            Subpixel::None => Self::None,
            Subpixel::HorizontalRgb => Self::HorizontalRgb,
            Subpixel::HorizontalBgr => Self::HorizontalBgr,
            Subpixel::VerticalRgb => Self::VerticalRgb,
            Subpixel::VerticalBgr => Self::VerticalBgr,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub enum OutputTransformSnapshot {
    #[default]
    #[serde(rename = "normal")]
    Normal,
    #[serde(rename = "rotate-90")]
    Rotate90,
    #[serde(rename = "rotate-180")]
    Rotate180,
    #[serde(rename = "rotate-270")]
    Rotate270,
    #[serde(rename = "flipped")]
    Flipped,
    #[serde(rename = "flipped-90")]
    Flipped90,
    #[serde(rename = "flipped-180")]
    Flipped180,
    #[serde(rename = "flipped-270")]
    Flipped270,
}

impl From<smithay::utils::Transform> for OutputTransformSnapshot {
    fn from(transform: smithay::utils::Transform) -> Self {
        use smithay::utils::Transform;
        match transform {
            Transform::Normal => Self::Normal,
            Transform::_90 => Self::Rotate90,
            Transform::_180 => Self::Rotate180,
            Transform::_270 => Self::Rotate270,
            Transform::Flipped => Self::Flipped,
            Transform::Flipped90 => Self::Flipped90,
            Transform::Flipped180 => Self::Flipped180,
            Transform::Flipped270 => Self::Flipped270,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputModeSnapshot {
    pub width: i32,
    pub height: i32,
    pub refresh_rate: f64,
    /// DRM pixel clock in kHz. `None` for outputs with no DRM mode behind
    /// them (nested/winit backends).
    ///
    /// Link-bandwidth arithmetic needs this and cannot derive it: width *
    /// height * refresh understates the real rate, because blanking is time
    /// actually spent transmitting. 3840x2160@60 is 594 MHz, not the 497.7
    /// MHz the active pixels alone suggest.
    pub clock_khz: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputPositionSnapshot {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerPositionSnapshot {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// What kind of surface an xdg_popup is (transitively) attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PopupParentKindSnapshot {
    Layer,
    Window,
}

/// TypeScript-facing snapshot of a mapped xdg_popup, used to evaluate
/// per-popup effects (`COMPOSITOR.effect.popup`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaylandPopupSnapshot {
    pub id: String,
    /// Runtime id of the root surface this popup belongs to.
    pub parent_id: String,
    pub parent_kind: PopupParentKindSnapshot,
    pub output_name: String,
    /// Output-local logical rect of the popup's geometry box.
    pub position: LayerPositionSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LayerKindSnapshot {
    Background,
    Bottom,
    Top,
    Overlay,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowTransform {
    pub origin: TransformOrigin,
    pub translate_x: f64,
    pub translate_y: f64,
    pub scale_x: f64,
    pub scale_y: f64,
    pub opacity: f32,
}

impl Default for WindowTransform {
    fn default() -> Self {
        Self {
            origin: TransformOrigin { x: 0.5, y: 0.5 },
            translate_x: 0.0,
            translate_y: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
            opacity: 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransformOrigin {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWindowState {
    #[serde(default)]
    pub managed: bool,
    pub rect: Option<ManagedWindowRectSnapshot>,
    pub workspace: Option<serde_json::Value>,
    #[serde(default, rename = "visibleOutputs")]
    pub visible_outputs: Option<Vec<String>>,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default)]
    pub idle: bool,
    #[serde(default = "default_true")]
    pub interactive: bool,
    #[serde(default)]
    pub force_rect_size: bool,
    /// `ManagedWindow::client_size` in shojiwm_rs, which the TS bridge does
    /// not carry: the size the client is configured to while
    /// `force_rect_size` is off, in place of the rect less the decorations.
    #[serde(default)]
    pub client_size: Option<(i32, i32)>,
    #[serde(default)]
    pub tiled: bool,
    /// Per-window tearing permission set from the TS config (`<ManagedWindow allowTearing>`).
    /// `None` means unspecified — the compositor falls back to the client's `wp_tearing_control`
    /// hint. `Some(_)` overrides that hint. Consumed by the fullscreen tearing fast path in
    /// `backend::tty` (`should_tear`).
    #[serde(default)]
    pub allow_tearing: Option<bool>,
    /// `<ManagedWindow confinePointer>`: while the window has keyboard focus, pointer motion
    /// that starts over its client area stays there, whether or not the client asks for a
    /// pointer confinement. Applied in `input` (`confine_pointer_window_area`).
    #[serde(default)]
    pub confine_pointer: bool,
    /// `<ManagedWindow aboveFullscreen>`: the window floats over a fullscreen
    /// one without ending its hold on the output. The Top layer stays behind
    /// the fullscreen window, for the pointer as for the eye, as long as the
    /// first window under the ones so marked is fullscreen.
    #[serde(default)]
    pub above_fullscreen: bool,
    #[serde(default)]
    pub z_index: Option<i32>,
    #[serde(default)]
    pub transform: WindowTransform,
    /// `ManagedWindow::motion_blur` in shojiwm_rs, which the TS bridge does
    /// not carry: the streak the window leaves this frame,
    /// as its whole length along x and y in logical pixels (its speed times
    /// the shutter the config picks). Zero draws the window as it is; any
    /// other value blurs the pixels it covers along that line once it is
    /// drawn (`backend::motion_blur`).
    #[serde(default)]
    pub motion_blur: [f64; 2],
    /// Rendering policy for the window's client surface tree from
    /// `COMPOSITOR.rendering.surfacePolicy` (`kind: "toplevel"`). `None`
    /// keeps compositor defaults. Consumed by the backend client-element
    /// paths (opaque-region handling).
    #[serde(default)]
    pub surface_policy: Option<crate::ssd::SurfacePolicy>,
}

impl Default for ManagedWindowState {
    fn default() -> Self {
        Self {
            rect: None,
            managed: false,
            workspace: None,
            visible_outputs: None,
            visible: true,
            idle: false,
            interactive: true,
            force_rect_size: false,
            client_size: None,
            tiled: false,
            allow_tearing: None,
            confine_pointer: false,
            above_fullscreen: false,
            z_index: None,
            transform: WindowTransform::default(),
            motion_blur: [0.0; 2],
            surface_policy: None,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WaylandWindowAction {
    Close,
    FinalizeClose,
    Maximize,
    Unmaximize,
    Minimize,
    Fullscreen,
    Unfullscreen,
    Focus,
    /// Focus the window because it was asked for by name. Unlike `Focus`,
    /// it is not refused in favour of a window that opened later.
    FocusOnRequest,
    /// Take the keyboard from the window if it has it. No window has it
    /// then, until one is focused.
    Unfocus,
    /// Hand the window to the button the pointer holds down: it is dragged
    /// until the button is let go, as if its client had asked for the move.
    /// Nothing with no button down.
    Move,
    /// Make the window's shortcuts inhibitor active again after
    /// `RestoreShortcuts`. Nothing when it holds none.
    InhibitShortcuts,
    /// Make the window's shortcuts inhibitor inactive: the compositor's
    /// shortcuts are its own again until `InhibitShortcuts` (Mutter's
    /// `restore-shortcuts`). The inhibitor stays.
    RestoreShortcuts,
    ScheduleAnimation,
    CancelAnimation,
}

impl ShojiWM {
    /// Build a TypeScript-facing window snapshot for a mapped window.
    pub fn snapshot_window(&self, window: &Window) -> WaylandWindowSnapshot {
        let Some(toplevel) = window.toplevel() else {
            return self.snapshot_x11_window(window);
        };

        let (title, app_id) = with_states(toplevel.wl_surface(), |states| {
            let role = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .expect("xdg toplevel surface should have role data")
                .lock()
                .expect("xdg toplevel role mutex poisoned");

            (role.title.clone().unwrap_or_default(), role.app_id.clone())
        });
        let initial_configure_sent = toplevel.is_initial_configure_sent();
        let (min_size, max_size) = with_states(toplevel.wl_surface(), |states| {
            let mut guard = states.cached_state.get::<SurfaceCachedState>();
            let data = if initial_configure_sent {
                guard.current()
            } else {
                // Before the first configure the client may already have
                // double-buffered min/max size constraints. Those constraints
                // are not committed yet, but they are exactly what initial
                // placement needs to decide whether a window is tileable.
                guard.pending()
            };
            (data.min_size, data.max_size)
        });
        let size_constraints = window_size_constraints(min_size, max_size);
        let is_resizable = window_constraints_are_resizable(min_size, max_size);
        let parent_surface = toplevel.parent();
        let parent_id = parent_surface
            .as_ref()
            .and_then(|surface| self.runtime_id_for_toplevel_surface(surface));
        let is_transient = parent_surface.is_some();
        let suggests_float = xdg_suggests_float(is_transient, min_size, max_size)
            || crate::state::satellite_suggests_float(&toplevel);

        // Active window, not raw keyboard focus: a layer-shell panel that
        // borrowed the keyboard must not make every window report itself as
        // unfocused. See `ShojiWM::activated_window_surface`.
        let is_focused = self
            .activated_window_surface()
            .is_some_and(|surface| Self::window_matches_root_surface(window, &surface));
        let (_pending_activated, is_maximized, is_fullscreen) =
            toplevel.with_pending_state(|state| {
                (
                    state.states.contains(xdg_toplevel::State::Activated),
                    state.states.contains(xdg_toplevel::State::Maximized),
                    state.states.contains(xdg_toplevel::State::Fullscreen),
                )
            });
        let position = self
            .space
            .element_location(window)
            .map(|loc| {
                let geometry = crate::handlers::settled_geometry(window);
                WindowPositionSnapshot {
                    x: (loc.x + geometry.loc.x) as f64,
                    y: (loc.y + geometry.loc.y) as f64,
                    width: geometry.size.w as f64,
                    height: geometry.size.h as f64,
                }
            })
            .unwrap_or_default();

        let runtime_id = if let Some(existing) = self.window_decorations.get(window) {
            existing.snapshot.id.clone()
        } else {
            runtime_id_for_window(window)
        };
        let rect = self
            .window_decorations
            .get(window)
            .map(|decoration| WindowPositionSnapshot {
                x: decoration.layout.root.rect.x as f64,
                y: decoration.layout.root.rect.y as f64,
                width: decoration.layout.root.rect.width as f64,
                height: decoration.layout.root.rect.height as f64,
            })
            .unwrap_or(position);

        WaylandWindowSnapshot {
            output_name: self.primary_output_name_for_window(window),
            id: runtime_id,
            title,
            app_id: app_id.clone(),
            position,
            rect,
            is_focused,
            // ShojiWM is currently a floating WM; expose that policy explicitly.
            is_floating: true,
            is_maximized,
            is_fullscreen,
            is_xwayland: false,
            decoration: self.window_decoration_snapshot(toplevel.wl_surface(), false),
            size_constraints,
            is_resizable,
            is_transient,
            suggests_float,
            parent_id,
            icon: app_id.as_ref().map(|name| WindowIconSnapshot {
                name: Some(name.clone()),
                bytes: None,
            }),
            interaction: DecorationInteractionSnapshot::default(),
            plasma: crate::protocols::plasma_shell::plasma_surface_snapshot(toplevel.wl_surface()),
            minimized_geometry: self.plasma_minimized_geometry(window),
            foreign_toplevel_id: foreign_toplevel_id(window),
            tag: toplevel_tag(toplevel.wl_surface()),
            content_type: window_content_type(toplevel.wl_surface()),
            shortcuts_inhibited: self.shortcuts_inhibited(toplevel.wl_surface()),
            x11: None,
            pid: toplevel
                .wl_surface()
                .client()
                .and_then(|client| crate::state::client_pid(&self.display_handle, &client)),
            buffer_gpu: crate::client_gpu::surface_buffer_gpu(toplevel.wl_surface()),
            client_gpu: crate::client_gpu::window_client_gpu(toplevel.wl_surface()),
        }
    }

    fn snapshot_x11_window(&self, window: &Window) -> WaylandWindowSnapshot {
        let Some(x11) = window.x11_surface() else {
            return WaylandWindowSnapshot {
                pid: None,
                buffer_gpu: None,
                client_gpu: None,
                output_name: None,
                id: "unknown".into(),
                title: String::new(),
                app_id: None,
                position: WindowPositionSnapshot::default(),
                rect: WindowPositionSnapshot::default(),
                is_focused: false,
                is_floating: true,
                is_maximized: false,
                is_fullscreen: false,
                is_xwayland: false,
                decoration: WindowDecorationStateSnapshot::default(),
                size_constraints: WindowSizeConstraintsSnapshot::default(),
                is_resizable: true,
                is_transient: false,
                suggests_float: false,
                parent_id: None,
                icon: None,
                interaction: DecorationInteractionSnapshot::default(),
                plasma: None,
                minimized_geometry: None,
                foreign_toplevel_id: None,
                tag: None,
                content_type: None,
                shortcuts_inhibited: false,
                x11: None,
            };
        };

        let title = x11.title();
        let class = x11.class();
        let app_id = (!class.is_empty()).then_some(class);
        let min_size = x11.min_size().unwrap_or_default();
        let max_size = x11.max_size().unwrap_or_default();
        let size_constraints = window_size_constraints(min_size, max_size);
        let is_resizable = window_constraints_are_resizable(min_size, max_size);
        let transient_for = x11.is_transient_for();
        // The parent's runtime id where it is mapped, as an xdg toplevel's.
        let parent_id = transient_for.map(|parent| {
            self.space
                .elements()
                .find(|window| {
                    window
                        .x11_surface()
                        .is_some_and(|surface| surface.window_id() == parent)
                })
                .map(|window| {
                    self.window_decorations
                        .get(window)
                        .map(|decoration| decoration.snapshot.id.clone())
                        .unwrap_or_else(|| runtime_id_for_window(window))
                })
                .unwrap_or_else(|| format!("x11:{parent}"))
        });
        let is_transient = parent_id.is_some() || x11.is_modal();
        let suggests_float = x11_suggests_float(
            x11.window_type(),
            is_transient || x11.is_override_redirect(),
            min_size,
            max_size,
        );

        // Active window, not raw keyboard focus — see the xdg-toplevel branch
        // above and `ShojiWM::activated_window_surface`.
        let is_focused = self
            .activated_window_surface()
            .is_some_and(|surface| Self::window_matches_root_surface(window, &surface));

        let position = self
            .space
            .element_location(window)
            .map(|loc| {
                let geometry = window.geometry();
                WindowPositionSnapshot {
                    x: (loc.x + geometry.loc.x) as f64,
                    y: (loc.y + geometry.loc.y) as f64,
                    width: geometry.size.w.max(1) as f64,
                    height: geometry.size.h.max(1) as f64,
                }
            })
            .unwrap_or_default();

        let runtime_id = if let Some(existing) = self.window_decorations.get(window) {
            existing.snapshot.id.clone()
        } else {
            runtime_id_for_window(window)
        };
        let rect = self
            .window_decorations
            .get(window)
            .map(|decoration| WindowPositionSnapshot {
                x: decoration.layout.root.rect.x as f64,
                y: decoration.layout.root.rect.y as f64,
                width: decoration.layout.root.rect.width as f64,
                height: decoration.layout.root.rect.height as f64,
            })
            .unwrap_or(position);

        WaylandWindowSnapshot {
            output_name: self.primary_output_name_for_window(window),
            id: runtime_id,
            title,
            app_id: app_id.clone(),
            position,
            rect,
            is_focused,
            is_floating: true,
            is_maximized: false,
            is_fullscreen: false,
            is_xwayland: true,
            decoration: WindowDecorationStateSnapshot {
                protocol: WindowDecorationProtocolSnapshot::Xwayland,
                ..WindowDecorationStateSnapshot::default()
            },
            size_constraints,
            is_resizable,
            is_transient,
            suggests_float,
            parent_id,
            icon: app_id.as_ref().map(|name| WindowIconSnapshot {
                name: Some(name.clone()),
                bytes: None,
            }),
            interaction: DecorationInteractionSnapshot::default(),
            plasma: None,
            minimized_geometry: self.plasma_minimized_geometry(window),
            foreign_toplevel_id: foreign_toplevel_id(window),
            tag: None,
            content_type: None,
            shortcuts_inhibited: false,
            x11: Some(X11WindowStateSnapshot {
                above: x11.is_above(),
                sticky: x11.is_sticky(),
                aspect: x11
                    .size_hints()
                    .and_then(|hints| hints.aspect)
                    .filter(|(least, most)| {
                        least.numerator > 0
                            && least.denominator > 0
                            && i64::from(least.numerator) * i64::from(most.denominator)
                                == i64::from(most.numerator) * i64::from(least.denominator)
                    })
                    .map(|(least, _)| f64::from(least.numerator) / f64::from(least.denominator)),
            }),
            pid: x11.pid().and_then(|pid| i32::try_from(pid).ok()),
            buffer_gpu: smithay::wayland::seat::WaylandFocus::wl_surface(window)
                .and_then(|surface| crate::client_gpu::surface_buffer_gpu(&surface)),
            client_gpu: smithay::wayland::seat::WaylandFocus::wl_surface(window)
                .and_then(|surface| crate::client_gpu::window_client_gpu(&surface)),
        }
    }

    pub fn snapshot_windows(&self) -> Vec<WaylandWindowSnapshot> {
        self.space
            .elements()
            .map(|window| self.snapshot_window(window))
            .collect()
    }

    fn runtime_id_for_toplevel_surface(&self, surface: &WlSurface) -> Option<String> {
        self.space.elements().find_map(|window| {
            let toplevel = window.toplevel()?;
            (toplevel.wl_surface() == surface).then(|| {
                self.window_decorations
                    .get(window)
                    .map(|decoration| decoration.snapshot.id.clone())
                    .unwrap_or_else(|| runtime_id_for_window(window))
            })
        })
    }

    pub fn snapshot_layer_surface(
        &self,
        output_name: &str,
        layer: &LayerSurface,
        geometry: smithay::utils::Rectangle<i32, smithay::utils::Logical>,
    ) -> WaylandLayerSnapshot {
        let state = layer.cached_state();
        WaylandLayerSnapshot {
            id: layer_runtime_id(layer),
            namespace: Some(layer.namespace().to_string()),
            layer: match layer.layer() {
                WlrLayer::Background => LayerKindSnapshot::Background,
                WlrLayer::Bottom => LayerKindSnapshot::Bottom,
                WlrLayer::Top => LayerKindSnapshot::Top,
                WlrLayer::Overlay => LayerKindSnapshot::Overlay,
            },
            output_name: output_name.to_string(),
            position: LayerPositionSnapshot {
                x: geometry.loc.x,
                y: geometry.loc.y,
                width: geometry.size.w,
                height: geometry.size.h,
            },
            anchor: LayerAnchorSnapshot {
                top: state.anchor.contains(WlrAnchor::TOP),
                bottom: state.anchor.contains(WlrAnchor::BOTTOM),
                left: state.anchor.contains(WlrAnchor::LEFT),
                right: state.anchor.contains(WlrAnchor::RIGHT),
            },
            exclusive_zone: match state.exclusive_zone {
                WlrExclusiveZone::Exclusive(size) => LayerExclusiveZoneSnapshot::Exclusive { size },
                WlrExclusiveZone::Neutral => LayerExclusiveZoneSnapshot::Neutral,
                WlrExclusiveZone::DontCare => LayerExclusiveZoneSnapshot::DontCare,
            },
            exclusive_edge: state.exclusive_edge.and_then(anchor_to_edge_snapshot),
            margin: LayerMarginSnapshot {
                top: state.margin.top,
                right: state.margin.right,
                bottom: state.margin.bottom,
                left: state.margin.left,
            },
            keyboard_interactivity: match state.keyboard_interactivity {
                WlrKeyboardInteractivity::None => KeyboardInteractivitySnapshot::None,
                WlrKeyboardInteractivity::OnDemand => KeyboardInteractivitySnapshot::OnDemand,
                WlrKeyboardInteractivity::Exclusive => KeyboardInteractivitySnapshot::Exclusive,
            },
            desired_size: LayerDesiredSizeSnapshot {
                width: state.size.w,
                height: state.size.h,
            },
            pid: layer
                .wl_surface()
                .client()
                .and_then(|client| crate::state::client_pid(&self.display_handle, &client)),
            blur_region: crate::backend::window::layer_blur_region(
                layer,
                geometry.size.w,
                geometry.size.h,
            )
            .map(|rects| {
                rects
                    .into_iter()
                    .map(|rect| LayerPositionSnapshot {
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                    })
                    .collect()
            }),
        }
    }

    pub fn snapshot_layers(&self) -> Vec<WaylandLayerSnapshot> {
        let mut layers = Vec::new();
        for output in self.space.outputs() {
            let output_name = output.name().to_string();
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                if let Some(geometry) = crate::layer_drift::layer_geometry(&map, output, layer) {
                    layers.push(self.snapshot_layer_surface(&output_name, layer, geometry));
                }
            }
        }
        layers
    }

    /// TypeScript-facing snapshots of all xdg_popups currently mapped on
    /// layer surfaces and toplevel windows. `position` is output-local
    /// logical, consistent with `WaylandLayerSnapshot::position` (the popup's
    /// geometry box, i.e. the rect a popup-level effect applies to).
    pub fn snapshot_popups(&self) -> Vec<WaylandPopupSnapshot> {
        let mut popups = Vec::new();
        for output in self.space.outputs() {
            let output_name = output.name().to_string();
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                let Some(geometry) = crate::layer_drift::layer_geometry(&map, output, layer) else {
                    continue;
                };
                let parent_id = layer_runtime_id(layer);
                for (popup, popup_offset) in
                    smithay::desktop::PopupManager::popups_for_surface(layer.wl_surface())
                {
                    let popup_geometry = popup.geometry();
                    popups.push(WaylandPopupSnapshot {
                        id: popup_runtime_id(popup.wl_surface()),
                        parent_id: parent_id.clone(),
                        parent_kind: PopupParentKindSnapshot::Layer,
                        output_name: output_name.clone(),
                        position: LayerPositionSnapshot {
                            x: geometry.loc.x + popup_offset.x,
                            y: geometry.loc.y + popup_offset.y,
                            width: popup_geometry.size.w,
                            height: popup_geometry.size.h,
                        },
                    });
                }
            }
        }

        // Toplevel window popups. The popup geometry box sits at the window's
        // space location + the popup's offset (relative to the parent's
        // geometry origin); assign each popup to the output containing it.
        for window in self.space.elements() {
            let Some(toplevel) = window.toplevel() else {
                continue;
            };
            let window_popups: Vec<_> =
                smithay::desktop::PopupManager::popups_for_surface(toplevel.wl_surface()).collect();
            if window_popups.is_empty() {
                continue;
            }
            let Some(window_location) = self.space.element_location(window) else {
                continue;
            };
            let parent_id = self
                .window_decorations
                .get(window)
                .map(|decoration| decoration.snapshot.id.clone())
                .unwrap_or_else(|| self.snapshot_window(window).id);
            for (popup, popup_offset) in window_popups {
                let popup_geometry = popup.geometry();
                let global = smithay::utils::Point::<i32, smithay::utils::Logical>::from((
                    window_location.x + popup_offset.x,
                    window_location.y + popup_offset.y,
                ));
                let Some((output_name, output_loc)) = self
                    .space
                    .outputs()
                    .find_map(|output| {
                        let geometry = self.space.output_geometry(output)?;
                        geometry
                            .contains(global)
                            .then(|| (output.name().to_string(), geometry.loc))
                    })
                    .or_else(|| {
                        self.space.outputs().next().and_then(|output| {
                            let geometry = self.space.output_geometry(output)?;
                            Some((output.name().to_string(), geometry.loc))
                        })
                    })
                else {
                    continue;
                };
                popups.push(WaylandPopupSnapshot {
                    id: popup_runtime_id(popup.wl_surface()),
                    parent_id: parent_id.clone(),
                    parent_kind: PopupParentKindSnapshot::Window,
                    output_name,
                    position: LayerPositionSnapshot {
                        x: global.x - output_loc.x,
                        y: global.y - output_loc.y,
                        width: popup_geometry.size.w,
                        height: popup_geometry.size.h,
                    },
                });
            }
        }
        popups
    }
}

fn window_size_constraints(
    min_size: smithay::utils::Size<i32, smithay::utils::Logical>,
    max_size: smithay::utils::Size<i32, smithay::utils::Logical>,
) -> WindowSizeConstraintsSnapshot {
    WindowSizeConstraintsSnapshot {
        min: size_constraint_snapshot(min_size),
        max: size_constraint_snapshot(max_size),
    }
}

fn size_constraint_snapshot(
    size: smithay::utils::Size<i32, smithay::utils::Logical>,
) -> Option<WindowSizeSnapshot> {
    (size.w > 0 || size.h > 0).then_some(WindowSizeSnapshot {
        width: size.w.max(0),
        height: size.h.max(0),
    })
}

/// Hyprland's `suggestsFloat` for an xdg toplevel (`WaylandBackend.cpp`
/// `traitsFrom`): a parent, or both minimums set and one axis fixed. The
/// xdg-dialog-v1 modal hint is not part of it: the protocol gives it no
/// effect without a parent, and a parent already floats the window. An X11
/// window carried by the embedded xwayland-satellite arrives as an xdg
/// toplevel; its X11 traits come from satellite (`FloatHints`).
fn xdg_suggests_float(
    has_parent: bool,
    min_size: smithay::utils::Size<i32, smithay::utils::Logical>,
    max_size: smithay::utils::Size<i32, smithay::utils::Logical>,
) -> bool {
    let fixed = min_size.w != 0
        && min_size.h != 0
        && (min_size.w == max_size.w || min_size.h == max_size.h);
    has_parent || fixed
}

/// Hyprland's X11 `suggestsFloat` (`X11Backend.cpp` `traitsFrom`) for a
/// window on ShojiWM's own X11 window manager: a float window type, a parent
/// or modal hint (`transient`), or both axes fixed. smithay's `X11Surface`
/// exposes neither `WM_WINDOW_ROLE` nor `_KDE_NET_WM_WINDOW_TYPE_OVERRIDE`,
/// so those two of Hyprland's predicates are missing here; the default
/// xwayland-satellite path has them.
fn x11_suggests_float(
    window_type: Option<WmWindowType>,
    transient: bool,
    min_size: smithay::utils::Size<i32, smithay::utils::Logical>,
    max_size: smithay::utils::Size<i32, smithay::utils::Logical>,
) -> bool {
    let fixed = min_size.w > 0 && min_size.h > 0 && min_size == max_size;
    transient
        || fixed
        || matches!(
            window_type,
            Some(
                WmWindowType::Dialog
                    | WmWindowType::Splash
                    | WmWindowType::Toolbar
                    | WmWindowType::Utility
                    | WmWindowType::Tooltip
                    | WmWindowType::PopupMenu
                    | WmWindowType::Dock
                    | WmWindowType::DropdownMenu
                    | WmWindowType::Menu
            )
        )
}

fn window_constraints_are_resizable(
    min_size: smithay::utils::Size<i32, smithay::utils::Logical>,
    max_size: smithay::utils::Size<i32, smithay::utils::Logical>,
) -> bool {
    let width_fixed = min_size.w > 0 && max_size.w > 0 && min_size.w == max_size.w;
    let height_fixed = min_size.h > 0 && max_size.h > 0 && min_size.h == max_size.h;
    !(width_fixed || height_fixed)
}

fn foreign_toplevel_id(window: &Window) -> Option<String> {
    window
        .user_data()
        .get::<smithay::wayland::foreign_toplevel_list::ForeignToplevelHandle>()
        .map(|handle| handle.identifier())
}

/// The `wp-content-type-v1` hint of a window, which a config can use to pick
/// VRR or a scaling filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowContentType {
    Photo,
    Video,
    Game,
}

pub(crate) fn window_content_type(surface: &WlSurface) -> Option<WindowContentType> {
    use smithay::reexports::wayland_protocols::wp::content_type::v1::server::wp_content_type_v1::Type;
    let content_type = with_states(surface, |states| {
        *states
            .cached_state
            .get::<smithay::wayland::content_type::ContentTypeSurfaceCachedState>()
            .current()
            .content_type()
    });
    match content_type {
        Type::Photo => Some(WindowContentType::Photo),
        Type::Video => Some(WindowContentType::Video),
        Type::Game => Some(WindowContentType::Game),
        _ => None,
    }
}

fn toplevel_tag(surface: &WlSurface) -> Option<String> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<smithay::wayland::xdg_toplevel_tag::XdgToplevelTagSurfaceData>()
            .and_then(|data| data.tag())
            .map(|tag| tag.to_string())
    })
}

/// Stable runtime id for a toplevel window (Wayland or X11). Backed by
/// `smithay::desktop::Window::id()`, a process-lifetime-unique counter, so
/// unlike the wl_surface protocol id / X11 XID it can't be recycled onto an
/// unrelated window after the original closes.
fn runtime_id_for_window(window: &Window) -> String {
    format!("0x{:x}", window.id())
}

pub fn layer_runtime_id(layer: &LayerSurface) -> String {
    let surface = layer.wl_surface();
    let protocol_id = surface.id().protocol_id();
    let client_id = surface
        .client()
        .map(|client| format!("{:?}", client.id()))
        .unwrap_or_else(|| "unknown-client".to_string());
    format!("{client_id}:{protocol_id}")
}

/// Stable runtime id for an xdg_popup surface (same client:protocol scheme as
/// windows and layers, so it is unique among all runtime ids).
pub fn popup_runtime_id(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> String {
    let protocol_id = surface.id().protocol_id();
    let client_id = surface
        .client()
        .map(|client| format!("{:?}", client.id()))
        .unwrap_or_else(|| "unknown-client".to_string());
    format!("{client_id}:{protocol_id}")
}

/// Reduce an `Anchor` bitset (smithay) to the single edge a layer wants its
/// exclusive zone applied to. Returns `None` for ambiguous combinations (e.g.
/// corners or empty), since the layer-shell `exclusive_edge` field is only
/// meaningful when one edge is chosen.
fn anchor_to_edge_snapshot(anchor: WlrAnchor) -> Option<LayerEdgeSnapshot> {
    match anchor {
        a if a == WlrAnchor::TOP => Some(LayerEdgeSnapshot::Top),
        a if a == WlrAnchor::BOTTOM => Some(LayerEdgeSnapshot::Bottom),
        a if a == WlrAnchor::LEFT => Some(LayerEdgeSnapshot::Left),
        a if a == WlrAnchor::RIGHT => Some(LayerEdgeSnapshot::Right),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PointerHitTargetSnapshot, WaylandWindowAction, WaylandWindowSnapshot, WmWindowType,
        x11_suggests_float, xdg_suggests_float,
    };

    #[test]
    fn an_xdg_window_floats_by_hyprlands_traits() {
        let size = |w, h| (w, h).into();
        assert!(xdg_suggests_float(true, size(0, 0), size(0, 0)));
        assert!(xdg_suggests_float(false, size(560, 249), size(560, 249)));
        assert!(xdg_suggests_float(false, size(400, 300), size(400, 0)));
        assert!(!xdg_suggests_float(false, size(400, 300), size(0, 0)));
        // A fixed width with no minimum height is not a fixed size.
        assert!(!xdg_suggests_float(false, size(400, 0), size(400, 0)));
    }

    #[test]
    fn an_x11_window_floats_by_hyprlands_traits() {
        let none = (0, 0).into();
        for kind in [
            WmWindowType::Dialog,
            WmWindowType::Utility,
            WmWindowType::Splash,
            WmWindowType::Toolbar,
            WmWindowType::Menu,
            WmWindowType::PopupMenu,
            WmWindowType::DropdownMenu,
            WmWindowType::Tooltip,
            WmWindowType::Dock,
        ] {
            assert!(
                x11_suggests_float(Some(kind), false, none, none),
                "{kind:?}"
            );
        }
        for kind in [
            None,
            Some(WmWindowType::Normal),
            Some(WmWindowType::Notification),
        ] {
            assert!(!x11_suggests_float(kind, false, none, none), "{kind:?}");
        }
        // WM_TRANSIENT_FOR or _NET_WM_STATE_MODAL on a normal window.
        assert!(x11_suggests_float(
            Some(WmWindowType::Normal),
            true,
            none,
            none
        ));
        // Both axes fixed floats; one axis does not, unlike an xdg toplevel.
        assert!(x11_suggests_float(
            None,
            false,
            (400, 300).into(),
            (400, 300).into()
        ));
        assert!(!x11_suggests_float(
            None,
            false,
            (400, 300).into(),
            (400, 0).into()
        ));
        assert!(!x11_suggests_float(
            None,
            false,
            (400, 0).into(),
            (800, 0).into()
        ));
    }

    #[test]
    fn foreign_toplevel_id_is_sent_once_known() {
        let mut snapshot = WaylandWindowSnapshot {
            pid: None,
            buffer_gpu: None,
            client_gpu: None,
            id: "0x1".into(),
            title: String::new(),
            app_id: None,
            position: Default::default(),
            rect: Default::default(),
            is_focused: false,
            is_floating: true,
            is_maximized: false,
            is_fullscreen: false,
            is_xwayland: false,
            decoration: Default::default(),
            size_constraints: Default::default(),
            is_resizable: true,
            is_transient: false,
            suggests_float: false,
            parent_id: None,
            icon: None,
            interaction: Default::default(),
            output_name: None,
            plasma: None,
            minimized_geometry: None,
            foreign_toplevel_id: None,
            tag: None,
            content_type: None,
            shortcuts_inhibited: false,
            x11: None,
        };
        let unmapped = serde_json::to_value(&snapshot).expect("serialize unmapped");
        assert!(unmapped.get("foreignToplevelId").is_none());

        snapshot.foreign_toplevel_id = Some("Zq3f8Kx0".into());
        let mapped = serde_json::to_value(&snapshot).expect("serialize mapped");
        assert_eq!(mapped["foreignToplevelId"], "Zq3f8Kx0");
    }

    #[test]
    fn pointer_hit_targets_serialize_for_runtime_events() {
        assert_eq!(
            serde_json::to_value(PointerHitTargetSnapshot::None).expect("serialize none"),
            serde_json::json!({ "kind": "none" }),
        );
        assert_eq!(
            serde_json::to_value(PointerHitTargetSnapshot::Window {
                window_id: "window-1".into(),
            })
            .expect("serialize window"),
            serde_json::json!({ "kind": "window", "windowId": "window-1" }),
        );
        assert_eq!(
            serde_json::to_value(PointerHitTargetSnapshot::Layer {
                layer_id: "layer-1".into(),
            })
            .expect("serialize layer"),
            serde_json::json!({ "kind": "layer", "layerId": "layer-1" }),
        );
    }

    #[test]
    fn wayland_window_actions_serialize_to_camel_case_strings() {
        let close = serde_json::to_string(&WaylandWindowAction::Close).expect("serialize close");
        let finalize_close = serde_json::to_string(&WaylandWindowAction::FinalizeClose)
            .expect("serialize finalize close");
        let maximize =
            serde_json::to_string(&WaylandWindowAction::Maximize).expect("serialize maximize");
        let unmaximize =
            serde_json::to_string(&WaylandWindowAction::Unmaximize).expect("serialize unmaximize");
        let minimize =
            serde_json::to_string(&WaylandWindowAction::Minimize).expect("serialize minimize");
        let focus = serde_json::to_string(&WaylandWindowAction::Focus).expect("serialize focus");
        let focus_on_request = serde_json::to_string(&WaylandWindowAction::FocusOnRequest)
            .expect("serialize focus on request");
        let unfocus =
            serde_json::to_string(&WaylandWindowAction::Unfocus).expect("serialize unfocus");
        let schedule_animation = serde_json::to_string(&WaylandWindowAction::ScheduleAnimation)
            .expect("serialize schedule animation");
        let cancel_animation = serde_json::to_string(&WaylandWindowAction::CancelAnimation)
            .expect("serialize cancel animation");

        assert_eq!(close, "\"close\"");
        assert_eq!(finalize_close, "\"finalizeClose\"");
        assert_eq!(maximize, "\"maximize\"");
        assert_eq!(unmaximize, "\"unmaximize\"");
        assert_eq!(minimize, "\"minimize\"");
        assert_eq!(focus, "\"focus\"");
        assert_eq!(focus_on_request, "\"focusOnRequest\"");
        assert_eq!(unfocus, "\"unfocus\"");
        assert_eq!(schedule_animation, "\"scheduleAnimation\"");
        assert_eq!(cancel_animation, "\"cancelAnimation\"");
    }
}
