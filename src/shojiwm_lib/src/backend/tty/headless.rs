//! The frames of an output with no connector ([`crate::headless_output`]).
//!
//! Nothing scans these out. Screen capture renders an output's scene into the
//! client's buffer on its own (see `render_surface`), so a frame here only
//! tracks damage, for the element states that drive frame callbacks and
//! presentation feedback, and a timer at the output's refresh rate stands in
//! for the vblank.

use std::time::{Duration, Instant};

use smithay::{
    backend::{
        drm::DrmNode,
        renderer::{ImportDma, damage::OutputDamageTracker},
    },
    desktop::utils::OutputPresentationFeedback,
    output::{Mode, Output},
    reexports::{
        calloop::{
            LoopHandle,
            timer::{TimeoutAction, Timer},
        },
        drm::control::{self, crtc},
    },
    utils::Transform,
    wayland::dmabuf::DmabufFeedbackBuilder,
};

use super::{
    SurfaceData, SurfaceDmabufFeedback, SurfaceTarget, TtyRedrawState, TtyRenderElements,
    TtyRenderFrameResult, announce_output_icc_profiles, frame_finish,
};
use crate::state::ShojiWM;

/// Raw CRTC ids of headless outputs start here, far above any a DRM device
/// hands out, so they share the surface map with real CRTCs.
const FIRST_HEADLESS_CRTC: u32 = 0x7f00_0000;

pub(super) struct HeadlessTarget {
    damage_tracker: OutputDamageTracker,
    /// The output state `damage_tracker` was made for.
    tracked: Option<(Mode, f64, Transform)>,
    in_flight: Option<OutputPresentationFeedback>,
    /// Bumped by every queued frame, so a stale timer does nothing.
    generation: u64,
    frame_duration: Duration,
    /// When the last frame completed. The next one completes on the grid of
    /// refresh periods from it, so the time a frame takes to render does not
    /// stretch the period.
    last_vblank: Option<Instant>,
    node: DrmNode,
    crtc: crtc::Handle,
    loop_handle: LoopHandle<'static, ShojiWM>,
}

impl HeadlessTarget {
    pub(super) fn render_frame(
        &mut self,
        output: &Output,
        elements: &[TtyRenderElements],
    ) -> Result<TtyRenderFrameResult, Box<dyn std::error::Error>> {
        let current = output.current_mode().map(|mode| {
            (
                mode,
                output.current_scale().fractional_scale(),
                output.current_transform(),
            )
        });
        if current != self.tracked {
            self.damage_tracker = OutputDamageTracker::from_output(output);
            self.tracked = current;
        }
        let (damage, states) = self.damage_tracker.damage_output(1, elements)?;
        Ok(TtyRenderFrameResult {
            is_empty: damage.is_none(),
            primary_scanout: false,
            primary_plane_kind: "headless",
            overlay_plane_count: 0,
            overlay_details: Vec::new(),
            cursor_plane_assigned: false,
            states,
        })
    }

    /// Complete the frame on the next refresh boundary, as a vblank would.
    pub(super) fn queue_frame(&mut self, feedback: OutputPresentationFeedback) {
        self.in_flight = Some(feedback);
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let (node, crtc) = (self.node, self.crtc);
        let deadline = next_vblank(self.last_vblank, self.frame_duration, Instant::now());
        self.last_vblank = Some(deadline);
        let timer = Timer::from_deadline(deadline);
        let inserted = self.loop_handle.insert_source(timer, move |_, _, state| {
            let current = state
                .tty_backends
                .get(&node)
                .and_then(|backend| backend.surfaces.get(&crtc))
                .and_then(|surface| match &surface.target {
                    SurfaceTarget::Headless(headless) => Some(headless.generation),
                    SurfaceTarget::Drm(_) => None,
                });
            if current == Some(generation) {
                let loop_handle = state.loop_handle.clone();
                frame_finish(state, &loop_handle, node, crtc, &mut None);
                state.flush_pointer_dispatch();
            }
            TimeoutAction::Drop
        });
        if let Err(error) = inserted {
            tracing::warn!(?error, "could not schedule a headless output frame");
        }
    }

    pub(super) fn frame_submitted(&mut self) -> Option<OutputPresentationFeedback> {
        self.in_flight.take()
    }

    pub(super) fn reset_buffers(&mut self) {
        self.tracked = None;
    }
}

/// Give `output` a surface in the render loop of the GPU clients render
/// with. Without a TTY backend (a nested session, or tests) it gets none.
pub(crate) fn attach_headless_output(
    state: &mut ShojiWM,
    output: &Output,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(node) = state
        .tty_render_node
        .filter(|node| state.tty_backends.contains_key(node))
        .or_else(|| state.tty_backends.keys().next().copied())
    else {
        return Ok(());
    };
    let mode = output
        .current_mode()
        .ok_or("a headless output needs a mode")?;
    let frame_duration = mode_frame_duration(mode);
    let loop_handle = state.loop_handle.clone();
    let backend = state.tty_backends.get_mut(&node).unwrap();
    let crtc = (FIRST_HEADLESS_CRTC..u32::MAX)
        .filter_map(control::from_u32::<crtc::Handle>)
        .find(|crtc| !backend.surfaces.contains_key(crtc))
        .ok_or("no free headless output id")?;
    let render =
        DmabufFeedbackBuilder::new(node.dev_id(), backend.renderer.dmabuf_formats()).build()?;
    let target = HeadlessTarget {
        damage_tracker: OutputDamageTracker::from_output(output),
        tracked: None,
        in_flight: None,
        generation: 0,
        frame_duration,
        last_vblank: None,
        node,
        crtc,
        loop_handle,
    };
    let mut surface = SurfaceData::new(
        output.clone(),
        SurfaceTarget::Headless(target),
        Vec::new(),
        SurfaceDmabufFeedback {
            scanout: render.clone(),
            render,
        },
        frame_duration,
        false,
        None,
    );
    surface.redraw_state = TtyRedrawState::Queued;
    backend.surfaces.insert(crtc, surface);
    announce_output_icc_profiles(state);
    Ok(())
}

/// The first refresh boundary after `now` on the grid `last` started, `last`
/// itself while it is still ahead, or one period from `now` with no grid yet.
fn next_vblank(last: Option<Instant>, period: Duration, now: Instant) -> Instant {
    let Some(last) = last.filter(|_| !period.is_zero()) else {
        return now + period;
    };
    if last > now {
        return last;
    }
    let behind = now.duration_since(last).as_nanos() / period.as_nanos();
    last + period * (behind as u32 + 1)
}

fn mode_frame_duration(mode: Mode) -> Duration {
    Duration::from_secs_f64(1_000f64 / mode.refresh.max(1) as f64)
}

/// Pace `output`'s frames at its current mode's refresh rate.
pub(crate) fn headless_output_mode_changed(state: &mut ShojiWM, output: &Output) {
    let Some(mode) = output.current_mode() else {
        return;
    };
    let frame_duration = mode_frame_duration(mode);
    for backend in state.tty_backends.values_mut() {
        for surface in backend.surfaces.values_mut() {
            if surface.output != *output {
                continue;
            }
            if let SurfaceTarget::Headless(headless) = &mut surface.target {
                headless.frame_duration = frame_duration;
                surface.frame_duration = frame_duration;
            }
        }
    }
}

/// Take `output` out of the render loop.
pub(crate) fn detach_headless_output(state: &mut ShojiWM, output: &Output) {
    for backend in state.tty_backends.values_mut() {
        backend.surfaces.retain(|_, surface| {
            !(matches!(surface.target, SurfaceTarget::Headless(_)) && surface.output == *output)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_complete_on_the_refresh_grid_however_long_they_render() {
        let period = Duration::from_nanos(8_333_333);
        let start = Instant::now();
        assert_eq!(next_vblank(None, period, start), start + period);
        let first = start + period;
        let late_render = first + Duration::from_millis(3);
        assert_eq!(
            next_vblank(Some(first), period, late_render),
            first + period
        );
        let idle = first + period * 5 + Duration::from_millis(1);
        assert_eq!(next_vblank(Some(first), period, idle), first + period * 6);
    }
}
