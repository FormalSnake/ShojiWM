pub mod async_assets;
pub mod clipped_memory;
pub mod clipped_surface;
pub mod composition;
pub mod composition_caches;
pub mod composition_presentation_tests;
pub mod cursor_transform;
pub mod damage;
pub mod damage_blink;
pub mod decoration;
pub mod dnd;
pub mod fps_counter;
pub mod gpu_memory;
pub mod hdr_cursor;
pub mod hdr_pipeline;
pub mod icon;
pub mod image_copy_capture_render;
pub mod lock_blank;
pub mod lock_scene;
pub mod motion_blur;
pub mod overlay;
pub mod paint;
pub mod render_failure;
pub mod scene3d;
pub mod screencopy_render;
pub mod shader_effect;
pub mod signature;
pub mod snapshot;
pub mod text;
pub mod transform_probe_tests;
pub mod tty;
pub mod visual;
pub mod window;
pub mod winit;

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        drm::{DrmNode, NodeType},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    reexports::{calloop::EventLoop, input::Libinput, wayland_server::Display},
};
use tracing::{error, info, trace, warn};

use crate::{
    activation_environment::publish_activation_environment,
    backend::tty::{
        device_added, device_changed, device_removed, pause_tty_session, render_if_needed,
        resume_tty_session, try_fast_cursor_move,
    },
    config::tty_output_names_match,
    state::ShojiWM,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShojiWMBackend {
    WInit,
    TTY,
}

impl ShojiWMBackend {
    pub fn run(
        &self,
        runtime: crate::runtime_api::RuntimeBoot,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match self {
            ShojiWMBackend::WInit => run_winit(runtime),
            ShojiWMBackend::TTY => run_tty_udev(runtime),
        }
    }
}

/// Takes a window's close snapshot from what it shows now, with whichever backend is
/// running. Called right before a close can take that content away: a close request, the
/// client's unmap (a null buffer commit) and the toplevel's destruction.
pub(crate) fn capture_live_snapshot_for_close(
    state: &mut ShojiWM,
    window: &smithay::desktop::Window,
) -> Result<bool, smithay::backend::renderer::gles::GlesError> {
    if state.winit_backend.is_some() {
        winit::capture_live_snapshot_for_close(state, window)
    } else {
        tty::capture_live_snapshot_for_close(state, window)
    }
}

/// `capture_live_snapshot_for_close` for a `destroyed` hook, which can run inside
/// libwayland's destruction of the client, where a panic cannot unwind: a failed capture
/// costs the close its animation, never the session.
pub(crate) fn capture_snapshot_in_destructor(
    state: &mut ShojiWM,
    window: &smithay::desktop::Window,
) {
    let captured = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        capture_live_snapshot_for_close(state, window)
    }));
    match captured {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            warn!(
                ?error,
                "failed to capture a destroyed window for its closing animation"
            );
        }
        Err(_) => error!("capturing a destroyed window for its closing animation panicked"),
    }
}

fn tty_maintenance_debug_enabled() -> bool {
    std::env::var_os("SHOJI_TTY_MAINTENANCE_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
}

fn run_winit(runtime: crate::runtime_api::RuntimeBoot) -> Result<(), Box<dyn std::error::Error>> {
    crate::activation_environment::disable_by_default();
    let mut event_loop: EventLoop<ShojiWM> = EventLoop::try_new()?;
    let display: Display<ShojiWM> = Display::new()?;
    let mut state = ShojiWM::new(&mut event_loop, display, &runtime);
    publish_activation_environment("winit-wayland-display-pre-init");

    info!("initializing winit backend");
    winit::init_winit(&mut event_loop, &mut state)?;

    crate::process_env::set_var("WAYLAND_DISPLAY", &state.socket_name);
    let _control_socket = crate::control_socket::start(&event_loop.handle(), &state.socket_name);
    publish_activation_environment("winit-wayland-display");

    state.start_xwayland(&event_loop);
    state.enable_initial_decoration_runtime();
    state.warp_cursor_to_initial_output_center();
    state.warmup_decoration_runtime();

    event_loop.run(None, &mut state, |_| {})?;
    Ok(())
}

/// How long the session's start waits out another process holding a card's master.
const CARD_PATIENCE: Duration = Duration::from_secs(5);

pub fn run_tty_udev(
    runtime: crate::runtime_api::RuntimeBoot,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::priority::raise_event_loop_thread();
    let mut event_loop: EventLoop<ShojiWM> = EventLoop::try_new()?;
    let display: Display<ShojiWM> = Display::new()?;
    let mut state = ShojiWM::new(&mut event_loop, display, &runtime);
    crate::process_env::set_var("WAYLAND_DISPLAY", &state.socket_name);
    let _control_socket = crate::control_socket::start(&event_loop.handle(), &state.socket_name);

    let (mut session, session_notifier) = LibSeatSession::new()?;
    let seat_name = session.seat();
    info!(seat = %seat_name, "initialized tty session");
    state.tty_session = Some(session.clone());

    let udev = UdevBackend::new(&seat_name)?;
    crate::backlight::start_monitor(&event_loop.handle());

    let mut libinput =
        Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into());
    libinput.udev_assign_seat(&seat_name).map_err(|_| "")?;
    let libinput_backend = LibinputInputBackend::new(libinput.clone());

    event_loop
        .handle()
        .insert_source(libinput_backend, |event, _, state| {
            if !state.tty_session_active {
                return;
            }
            state.record_event_source_wake("libinput");
            state.request_tty_maintenance("libinput");
            state.handle_libinput_input_event(&event);
            state.process_input_event(event);
        })?;

    event_loop.handle().insert_source(
        session_notifier,
        move |event, &mut (), state| match event {
            SessionEvent::PauseSession => {
                info!("pausing tty session");
                state.pause_input_session();
                libinput.suspend();
                pause_tty_session(state);
            }
            SessionEvent::ActivateSession => {
                info!("resuming tty session");
                state.resume_input_session();
                if let Err(err) = libinput.resume() {
                    warn!(?err, "failed to resume libinput context");
                }
                resume_tty_session(state);
                state.reapply_gamma();
            }
        },
    )?;

    let primary_node = primary_gpu(session.seat())?
        .as_ref()
        .map(DrmNode::from_path)
        .transpose()?;
    if let Some(primary_node) = primary_node {
        info!(?primary_node, "selected primary drm node");
    } else {
        warn!("no primary drm node reported by smithay");
    }

    let mut candidates = udev
        .device_list()
        .map(|(dev_id, path)| {
            let node = DrmNode::from_dev_id(dev_id)?;
            Ok(TtyDeviceCandidate {
                node,
                path: path.to_path_buf(),
                connected_connectors: connected_drm_connectors(path),
                is_primary: primary_node.is_some_and(|primary| primary == node),
                kind: GpuKind::of_card(path),
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    // udev hands the devices out of a hash map: without this the first one, which becomes the
    // GPU clients render with, could change from one start to the next.
    candidates.sort_by(|a, b| a.path.cmp(&b.path));

    if candidates.is_empty() {
        return Err("no drm devices found for tty backend".into());
    }

    for candidate in &candidates {
        if candidate.connected_connectors.is_empty() {
            info!(
                ?candidate.node,
                path = ?candidate.path,
                is_primary = candidate.is_primary,
                kind = ?candidate.kind,
                "discovered drm device without connected connectors"
            );
        } else {
            info!(
                ?candidate.node,
                path = ?candidate.path,
                is_primary = candidate.is_primary,
                kind = ?candidate.kind,
                connectors = ?candidate.connected_connectors,
                "discovered drm device with connected connectors"
            );
        }
    }

    let mut selected_devices = select_tty_devices(&candidates)?;
    let render_device = std::env::var("SHOJI_RENDER_DEVICE")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| runtime.render_device());
    if let Some(render_device) = render_device {
        match RenderDevice::parse(&render_device) {
            Some(preference) => {
                if !put_render_device_first(&mut selected_devices, &preference) {
                    warn!(
                        render_device,
                        "no opened drm device matches the render device; keeping the default"
                    );
                }
            }
            None => warn!(
                render_device,
                "render device is not a path, `integrated` or `discrete`; keeping the default"
            ),
        }
    }
    state.tty_device_paths = selected_devices
        .iter()
        .map(|candidate| (candidate.node, candidate.path.clone()))
        .collect();
    info!(
        selected = ?selected_devices
            .iter()
            .map(|candidate| candidate.path.clone())
            .collect::<Vec<_>>(),
        "selected tty drm devices"
    );

    for (index, candidate) in selected_devices.into_iter().enumerate() {
        let outputs_before = state.space.outputs().count();
        info!(
            ?candidate.node,
            path = ?candidate.path,
            connectors = ?candidate.connected_connectors,
            "initializing drm device"
        );
        let added = device_added(
            &mut state,
            &event_loop.handle(),
            &mut session,
            candidate.node,
            &candidate.path,
            CARD_PATIENCE,
        );
        match added {
            Ok(()) => {}
            // The first one is the GPU clients render with; there is no session without it.
            Err(err) if index == 0 => return Err(err),
            Err(err) => {
                warn!(
                    ?candidate.node,
                    path = ?candidate.path,
                    ?err,
                    "failed to initialize drm device; its outputs stay dark"
                );
                if state.tty_backends.contains_key(&candidate.node) {
                    device_removed(&mut state, candidate.node);
                }
                continue;
            }
        }

        let outputs_after = state.space.outputs().count();
        if outputs_after == outputs_before {
            warn!(
                ?candidate.node,
                path = ?candidate.path,
                "drm device initialized but did not add any outputs"
            );
        }
    }

    let udev_loop_handle = event_loop.handle();
    let mut udev_session = session.clone();
    event_loop
        .handle()
        .insert_source(udev, move |event, _, state| {
            state.record_event_source_wake("udev");
            match event {
                UdevEvent::Added { device_id, path } => {
                    let Ok(node) = DrmNode::from_dev_id(device_id) else {
                        warn!(?device_id, ?path, "failed to resolve added drm node");
                        return;
                    };
                    if state.tty_backends.contains_key(&node) {
                        return;
                    }
                    info!(?node, ?path, "udev added drm device");
                    if std::env::var_os("SHOJI_TTY_DRM_DEVICE").is_none() {
                        state.tty_device_paths.insert(node, path.clone());
                    }
                    if let Err(err) = device_added(
                        state,
                        &udev_loop_handle,
                        &mut udev_session,
                        node,
                        &path,
                        Duration::ZERO,
                    ) {
                        warn!(?node, ?path, ?err, "failed to initialize added drm device");
                        if state.tty_backends.contains_key(&node) {
                            device_removed(state, node);
                        }
                    }
                    state.notify_runtime_outputs_changed();
                }
                UdevEvent::Changed { device_id } => {
                    let Ok(node) = DrmNode::from_dev_id(device_id) else {
                        warn!(?device_id, "failed to resolve changed drm node");
                        return;
                    };
                    info!(?node, "udev drm device changed");
                    if !state.tty_session_active {
                        // Scanning connectors on a paused device half-applies
                        // the change: the scanner records the new topology but
                        // CRTC setup fails with DeviceInactive, and the first
                        // post-resume commit then fails its atomic test
                        // against the stale state. Re-run after resume.
                        info!(
                            ?node,
                            "tty session paused; deferring drm device change",
                        );
                        if !state.pending_tty_device_changes
                            .contains(
                                &node,
                            ) {
                            state.pending_tty_device_changes.push(node);
                        }
                        return;
                    }
                    if !state.tty_backends.contains_key(&node) {
                        tty::open_tty_device(state, node);
                        return;
                    }
                    if let Err(err) = device_changed(state, node) {
                        if tty::error_chain_has_permission_denied(err.as_ref()) {
                            // The flag above said the session was still active,
                            // but DRM master was in fact already gone — logind
                            // had not dispatched `PauseSession` yet. So this
                            // scan half-applied exactly as the comment above
                            // warns, and merely warning here would leave the
                            // new topology recorded with no working CRTC and
                            // nothing to re-arm it: both panels stay dark for
                            // the rest of the session.
                            //
                            // `render_surface` already drops the flag when it
                            // observes the loss first, but the loss can just as
                            // easily surface here — a connector event arriving
                            // at suspend entry reaches the scanner before any
                            // frame is queued. Close that door too: drop the
                            // flag and queue the node so the post-resume replay
                            // rebuilds this device from scratch.
                            info!(
                                ?node,
                                "drm device change lost drm access mid-scan; deferring until session resume",
                            );
                            state.tty_session_active = false;
                            if !state.pending_tty_device_changes.contains(&node) {
                                state.pending_tty_device_changes.push(node);
                            }
                            return;
                        }
                        warn!(?node, ?err, "failed to process drm device change");
                    }
                }
                UdevEvent::Removed { device_id } => {
                    let Ok(node) = DrmNode::from_dev_id(device_id) else {
                        warn!(?device_id, "failed to resolve removed drm node");
                        return;
                    };
                    device_removed(state, node);
                    state.tty_device_paths.remove(&node);
                }
            }
        })?;

    if state.space.outputs().next().is_none() {
        return Err(
            "tty backend did not find any connected drm outputs; set SHOJI_TTY_DRM_DEVICE=/dev/dri/cardN to override device selection"
                .into(),
        );
    }

    // Published once the cards are ours (Xwayland's start publishes too): the session manager
    // starts the session's clients when WAYLAND_DISPLAY appears, and the kernel makes whoever
    // opens a card with no master its master, so a client opening the card first
    // (nvidia-settings' autostart) left us EBUSY.
    publish_activation_environment("tty-wayland-display");
    state.start_xwayland(&event_loop);

    info!(socket = ?state.socket_name, "set wayland display for tty backend");
    state.enable_initial_decoration_runtime();
    state.warp_cursor_to_initial_output_center();
    state.warmup_decoration_runtime();
    tty::start_gpu_memory_sweep(&event_loop.handle());

    let maintenance_debug = tty_maintenance_debug_enabled();
    let mut last_idle_maintenance_at = Instant::now();
    let mut dispatch_failures = render_failure::FailureRun::default();
    while state.is_running {
        // Block until a real event arrives, matching niri's `event_loop.run(None, ...)`.
        // Using `Some(Duration::ZERO)` when `needs_redraw` is set spun the loop because
        // `refresh_window_decorations_for_output` (and other render-path code) calls
        // `schedule_redraw()` while rendering; that kept `needs_redraw=true` every turn,
        // and with an unconditional `flush_clients()` the spin became a 10k-iter/sec CPU
        // spike under Firefox. The redraw state machine + VBlank/frame-callback throttling
        // naturally rate-limit real work, so we don't need a non-blocking poll here.
        // A failed dispatch has usually lost one source's events and the next one works; only
        // a loop that keeps failing has nothing left to run.
        match event_loop.dispatch(None, &mut state) {
            Ok(()) => dispatch_failures.succeeded(),
            Err(error) => match dispatch_failures.failed(Instant::now()) {
                render_failure::FailureVerdict::Retry => {
                    error!(error = ?error, "tty event loop dispatch failed; continuing");
                }
                render_failure::FailureVerdict::Sustained => {
                    error!(
                        error = ?error,
                        "tty event loop dispatch keeps failing; shutting down"
                    );
                    break;
                }
            },
        }

        // Gated post-dispatch maintenance.
        //
        // The wayland-display fd is registered with level-triggered polling; when a client
        // (notably Firefox) leaves data buffered but `wl_event_loop_dispatch` reports zero fd
        // events, the source keeps firing every iteration. Running `space.refresh()` /
        // `cleanup_popups` / `flush_clients()` unconditionally on every spin turned that into
        // a >10k-iterations/sec busy loop. We keep the niri-style per-commit `schedule_redraw()`
        // discipline from `handlers::compositor` (so Firefox's non-presented root-surface
        // commits no longer wake the compositor), and gate maintenance here on real signals.
        //
        // Popup-heavy clients such as noctalia's right-click menu stay responsive because their
        // `xdg_popup` / `wl_subsurface` commits hit the `schedule_redraw()` branches in the
        // shell handlers, and `state.needs_redraw` is included in the gate below.
        let event_source_wakes = state.take_event_source_wake_counts();
        let maintenance_pending = state.take_tty_maintenance_pending();
        let maintenance_reasons = state.take_tty_maintenance_reasons();
        let dispatched_wayland_requests = state.take_wayland_display_dispatched_request_count();
        let allow_idle_maintenance = last_idle_maintenance_at.elapsed() >= Duration::from_secs(1);
        let should_run_maintenance = maintenance_pending
            || dispatched_wayland_requests > 0
            || state.needs_redraw
            || allow_idle_maintenance;

        if maintenance_debug
            && (should_run_maintenance
                || !event_source_wakes.is_empty()
                || dispatched_wayland_requests > 0)
        {
            info!(
                needs_redraw = state.needs_redraw,
                maintenance_pending,
                maintenance_reasons = ?maintenance_reasons,
                allow_idle_maintenance,
                dispatched_wayland_requests,
                event_source_wakes = ?event_source_wakes,
                "tty maintenance decision",
            );
        }

        let mut ran_pre_render_maintenance = false;
        if should_run_maintenance {
            ran_pre_render_maintenance = true;
            let window_count_before_refresh = state.space.elements().count();
            state.space.refresh();
            state.apply_declared_window_outputs();
            let window_count_after_refresh = state.space.elements().count();
            if window_count_after_refresh != window_count_before_refresh {
                state.schedule_redraw();
            }
            state.cleanup_popups_with_debug("tty-pre-render-maintenance");
            // Connectors whose first modeset was rejected -- typically the first
            // post-resume commit -- hold no surface and will never be offered by
            // the scanner again, because it already recorded them as connected.
            // This tick and `resume_tty_session` are the only things that re-arm
            // them; it is a no-op with an empty queue.
            tty::retry_pending_connectors(&mut state);
        }

        // Cursor fast path: pointer motion whose only visual effect is the
        // cursor position skips the full render and just moves the DRM cursor
        // plane. Any other pending damage wins — the full render repositions
        // the cursor plane anyway.
        if state.cursor_fast_move_pending {
            state.cursor_fast_move_pending = false;
            if !state.needs_redraw && !try_fast_cursor_move(&mut state, &event_loop.handle()) {
                state.schedule_redraw();
            }
        }

        let mut rendered_this_iteration = false;
        if state.needs_redraw {
            trace!("tty loop observed pending redraw");
            rendered_this_iteration = true;
        }
        // A render/page-flip failure here would otherwise propagate up to
        // `main() -> Result`, where Rust's default `Termination` prints it to
        // stderr and exits — bypassing both the tracing log and the panic hook
        // (it is an `Err` return, not a panic). Log it via tracing first so the
        // failure is captured in the session log before we tear down.
        let rendered = render_if_needed(&mut state, &event_loop.handle());
        tty::confirm_session_lock_when_shown(&mut state);
        if let Err(err) = rendered {
            // Safety net. Effect failures are normally absorbed where they happen (a broken
            // shader becomes a pass-through, a failing pipeline hands back its input); anything
            // config-caused that still gets this far costs a frame, not the session. A GLSL
            // typo used to end up here as `Gles(ShaderCompileError)` and killed the compositor
            // — on startup as well, leaving a session that could not boot.
            if crate::backend::tty::render_error_is_config_caused(err.as_ref()) {
                error!(error = ?err, "tty render iteration failed on a config-caused effect error; continuing");
                if state.config_error_report.is_none() {
                    state.config_error_report =
                        Some(crate::config_error::ConfigErrorReport::runtime(format!(
                            "rendering failed because of an effect in the config: {err}"
                        )));
                }
            } else {
                error!(error = ?err, "tty render iteration failed; shutting down");
                return Err(err);
            }
        }

        // Always flush client output buffers, even on iterations where we skipped
        // `space.refresh()` / popup cleanup. `flush_clients()` just writev()s each
        // client's pending output; the Firefox CPU regression came from `space.refresh()`
        // + `cleanup_popups()`, not from flushing. Skipping the flush delayed
        // server→client messages (pointer events, frame callbacks, protocol replies) that
        // don't themselves trigger `schedule_redraw`, which showed up as a small but
        // perceptible lag when opening the noctalia shell right-click menu.
        if let Err(error) = state.display_handle.flush_clients() {
            warn!(
                error = ?error,
                raw_os_error = ?error.raw_os_error(),
                "failed to flush pending wayland client events"
            );
        }
        if ran_pre_render_maintenance && !rendered_this_iteration && !state.needs_redraw {
            last_idle_maintenance_at = Instant::now();
        }
    }

    info!("tty backend loop exited");
    Ok(())
}

#[derive(Debug, Clone)]
struct TtyDeviceCandidate {
    node: DrmNode,
    path: PathBuf,
    connected_connectors: Vec<String>,
    is_primary: bool,
    kind: GpuKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuKind {
    Integrated,
    Discrete,
    Unknown,
}

impl GpuKind {
    /// Intel's and NVIDIA's drivers each drive one kind only. Other drivers (amdgpu) drive
    /// both, and their integrated GPU sits off PCI bus 0, so they are told apart by which
    /// one the firmware booted on, the integrated one on every hybrid laptop.
    fn from_facts(driver: Option<&str>, boot_vga: Option<bool>) -> Self {
        match (driver, boot_vga) {
            (Some("i915" | "xe"), _) => Self::Integrated,
            (Some("nvidia" | "nouveau"), _) => Self::Discrete,
            (_, Some(true)) => Self::Integrated,
            (_, Some(false)) => Self::Discrete,
            (_, None) => Self::Unknown,
        }
    }

    pub(crate) fn of_card(card_path: &Path) -> Self {
        let Some(card) = card_path.file_name() else {
            return Self::Unknown;
        };
        let device = Path::new("/sys/class/drm").join(card).join("device");
        let boot_vga = fs::read_to_string(device.join("boot_vga"))
            .ok()
            .map(|value| value.trim() == "1");
        Self::from_facts(card_driver(card_path).as_deref(), boot_vga)
    }
}

pub(crate) fn card_driver(card_path: &Path) -> Option<String> {
    let card = card_path.file_name()?;
    let driver = fs::read_link(Path::new("/sys/class/drm").join(card).join("device/driver")).ok()?;
    driver.file_name()?.to_str().map(str::to_owned)
}

/// `SHOJI_RENDER_DEVICE` / [`crate::runtime_api::RuntimeLauncher::render_device`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum RenderDevice {
    Path(PathBuf),
    Kind(GpuKind),
}

impl RenderDevice {
    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "" => None,
            "integrated" => Some(Self::Kind(GpuKind::Integrated)),
            "discrete" => Some(Self::Kind(GpuKind::Discrete)),
            path => Some(Self::Path(PathBuf::from(path))),
        }
    }

    fn matches(&self, path: &Path, kind: GpuKind, node: Option<DrmNode>) -> bool {
        match self {
            Self::Kind(wanted) => kind == *wanted,
            Self::Path(wanted) => {
                path_matches_override(path, wanted.as_os_str())
                    || DrmNode::from_path(wanted)
                        .ok()
                        .and_then(|wanted| wanted.node_with_type(NodeType::Primary)?.ok())
                        .is_some_and(|wanted| Some(wanted) == node)
            }
        }
    }
}

/// The first device opened is the one clients render with (`device_added`). Returns whether
/// one matched.
fn put_render_device_first(
    selected: &mut Vec<&TtyDeviceCandidate>,
    preference: &RenderDevice,
) -> bool {
    put_first(selected, |candidate| {
        preference.matches(&candidate.path, candidate.kind, Some(candidate.node))
    })
}

fn put_first<T>(items: &mut Vec<T>, matches: impl Fn(&T) -> bool) -> bool {
    let Some(index) = items.iter().position(matches) else {
        return false;
    };
    let item = items.remove(index);
    items.insert(0, item);
    true
}

fn select_tty_devices(
    candidates: &[TtyDeviceCandidate],
) -> Result<Vec<&TtyDeviceCandidate>, Box<dyn std::error::Error>> {
    let desired_outputs = std::env::var_os("SHOJI_TTY_OUTPUT")
        .map(|value| {
            value
                .to_string_lossy()
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|outputs| !outputs.is_empty());

    if let Some(override_value) = std::env::var_os("SHOJI_TTY_DRM_DEVICE") {
        if override_value == "all" {
            return Ok(candidates.iter().collect());
        }

        let override_values = override_value
            .to_string_lossy()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let selected = candidates
            .iter()
            .filter(|candidate| {
                override_values
                    .iter()
                    .any(|value| path_matches_override(&candidate.path, OsStr::new(value)))
            })
            .collect::<Vec<_>>();

        if selected.is_empty() {
            return Err(format!(
                "SHOJI_TTY_DRM_DEVICE={:?} did not match any discovered drm device",
                override_value
            )
            .into());
        }

        return Ok(selected);
    }

    let candidates = if let Some(desired_outputs) = &desired_outputs {
        let selected = candidates
            .iter()
            .filter(|candidate| {
                candidate.connected_connectors.iter().any(|connector| {
                    desired_outputs
                        .iter()
                        .any(|desired| tty_output_names_match(desired, connector))
                })
            })
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Err(format!(
                "SHOJI_TTY_OUTPUT={:?} did not match any connected drm connector",
                desired_outputs
            )
            .into());
        }
        selected
    } else {
        candidates.iter().collect::<Vec<_>>()
    };

    // Every GPU is opened, also the ones with nothing connected yet: monitors plugged into
    // them later are found by force-probing on udev change events, as in KWin (see
    // `tty::open_tty_device` for why a GPU is not opened on demand instead). The first one
    // opened becomes the GPU clients render with (it hosts the linux-dmabuf global), so it
    // goes first: the one driving the built-in panel, which on a hybrid laptop is the iGPU.
    // `primary_gpu` is no help there, since without a `boot_vga` GPU it falls back to the
    // lowest card number, which may well be the dGPU.
    let mut connected = candidates
        .iter()
        .copied()
        .filter(|candidate| !candidate.connected_connectors.is_empty())
        .collect::<Vec<_>>();
    if !connected.is_empty() {
        connected.sort_by_key(|candidate| {
            std::cmp::Reverse((
                candidate
                    .connected_connectors
                    .iter()
                    .any(|connector| is_internal_panel_connector(connector)),
                candidate.is_primary,
                candidate.connected_connectors.len(),
            ))
        });
        connected.extend(
            candidates
                .iter()
                .copied()
                .filter(|candidate| candidate.connected_connectors.is_empty()),
        );
        return Ok(connected);
    }

    let primary = candidates
        .iter()
        .filter(|candidate| candidate.is_primary)
        .collect::<Vec<_>>();
    if !primary.is_empty() {
        warn!("no connected drm connectors detected; falling back to primary gpu");
        return Ok(vec![primary[0]]);
    }

    warn!(
        "no connected drm connectors detected and no primary gpu match found; falling back to first drm device"
    );
    Ok(vec![&candidates[0]])
}

/// `cardN-eDP-1` and the like: a laptop's built-in panel.
fn is_internal_panel_connector(connector: &str) -> bool {
    let name = connector
        .split_once('-')
        .map_or(connector, |(_, name)| name);
    ["eDP", "LVDS", "DSI"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn path_matches_override(path: &Path, override_value: &OsStr) -> bool {
    path == Path::new(override_value) || path.file_name().is_some_and(|name| name == override_value)
}

pub(crate) fn connected_drm_connectors(card_path: &Path) -> Vec<String> {
    let Some(card_name) = card_path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };

    fs::read_dir("/sys/class/drm")
        .ok()
        .into_iter()
        .flat_map(|entries| entries.filter_map(Result::ok))
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            (name.starts_with(card_name) && name.as_bytes().get(card_name.len()) == Some(&b'-'))
                .then_some((name.to_string(), entry.path()))
        })
        .filter_map(|(name, path)| {
            let status = fs::read_to_string(path.join("status")).ok()?;
            (status.trim() == "connected").then_some(name)
        })
        .collect()
}

#[cfg(test)]
mod render_device_tests {
    use super::{GpuKind, RenderDevice, put_first};
    use std::path::{Path, PathBuf};

    #[test]
    fn drivers_that_drive_one_kind_decide_it_and_boot_vga_decides_the_rest() {
        assert_eq!(GpuKind::from_facts(Some("i915"), Some(false)), GpuKind::Integrated);
        assert_eq!(GpuKind::from_facts(Some("xe"), None), GpuKind::Integrated);
        assert_eq!(GpuKind::from_facts(Some("nvidia"), Some(true)), GpuKind::Discrete);
        assert_eq!(GpuKind::from_facts(Some("nouveau"), None), GpuKind::Discrete);
        assert_eq!(GpuKind::from_facts(Some("amdgpu"), Some(true)), GpuKind::Integrated);
        assert_eq!(GpuKind::from_facts(Some("amdgpu"), Some(false)), GpuKind::Discrete);
        assert_eq!(GpuKind::from_facts(Some("amdgpu"), None), GpuKind::Unknown);
    }

    #[test]
    fn the_render_device_is_a_kind_or_a_path() {
        assert_eq!(
            RenderDevice::parse("integrated"),
            Some(RenderDevice::Kind(GpuKind::Integrated))
        );
        assert_eq!(
            RenderDevice::parse(" discrete "),
            Some(RenderDevice::Kind(GpuKind::Discrete))
        );
        assert_eq!(
            RenderDevice::parse("/dev/dri/card2"),
            Some(RenderDevice::Path(PathBuf::from("/dev/dri/card2")))
        );
        assert_eq!(RenderDevice::parse(""), None);
    }

    /// g815: the RTX (card1) drives the AOC and the panel, the Arrow Lake iGPU (card2) the
    /// DualUp. Opened in path order, the RTX would come first.
    #[test]
    fn the_preferred_gpu_is_opened_first_and_the_rest_keep_their_order() {
        let gpus = [
            (Path::new("/dev/dri/card0"), GpuKind::Unknown),
            (Path::new("/dev/dri/card1"), GpuKind::Discrete),
            (Path::new("/dev/dri/card2"), GpuKind::Integrated),
        ];
        let order = |preference: &str| {
            let preference = RenderDevice::parse(preference).unwrap();
            let mut opened = gpus.to_vec();
            let matched = put_first(&mut opened, |(path, kind)| {
                preference.matches(path, *kind, None)
            });
            (
                matched,
                opened
                    .iter()
                    .map(|(path, _)| path.file_name().unwrap().to_str().unwrap())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(order("integrated"), (true, vec!["card2", "card0", "card1"]));
        assert_eq!(order("discrete"), (true, vec!["card1", "card0", "card2"]));
        assert_eq!(order("card2"), (true, vec!["card2", "card0", "card1"]));
        assert_eq!(order("/dev/dri/card1"), (true, vec!["card1", "card0", "card2"]));
        assert_eq!(order("/dev/dri/card9"), (false, vec!["card0", "card1", "card2"]));
    }
}
