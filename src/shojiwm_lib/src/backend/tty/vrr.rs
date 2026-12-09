//! Variable refresh rate on a DRM output: switched to the display config's
//! `vrr` setting, and kept off on a mode where the driver refused it.
//!
//! The switch itself is no commit of its own. `DrmCompositor::use_vrr` only
//! test-commits `VRR_ENABLED` and stages it, and the next frame's page flip
//! carries it, so the frame in flight keeps its presentation feedback and no
//! frame is dropped or shown twice for the switch.

use smithay::backend::drm::VrrSupport;
use smithay::reexports::drm::control::{Mode, connector};
use tracing::{info, warn};

use crate::ssd::OutputVrrState;

/// A mode, as far as a refusal tells modes apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ModeKey {
    size: (u16, u16),
    vrefresh: u32,
    clock: u32,
}

impl From<Mode> for ModeKey {
    fn from(mode: Mode) -> Self {
        Self {
            size: mode.size(),
            vrefresh: mode.vrefresh(),
            clock: mode.clock(),
        }
    }
}

/// The mode and connector a refusal holds for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VrrTarget {
    connector: connector::Handle,
    mode: ModeKey,
}

impl VrrTarget {
    pub(super) fn new(connector: connector::Handle, mode: impl Into<ModeKey>) -> Self {
        Self {
            connector,
            mode: mode.into(),
        }
    }
}

/// What the switch needs of the output's `DrmCompositor`.
pub(super) trait VrrControl {
    fn vrr_enabled(&self) -> bool;
    fn vrr_capable(&self) -> Result<bool, String>;
    fn commit_pending(&self) -> bool;
    fn use_vrr(&mut self, vrr: bool) -> Result<(), String>;
}

#[derive(Debug, Default)]
pub(super) struct VrrSwitch {
    state: OutputVrrState,
    refused: Option<(VrrTarget, OutputVrrState)>,
    connector: Option<connector::Handle>,
}

impl VrrSwitch {
    pub(super) fn state(&self) -> OutputVrrState {
        self.state
    }

    fn refusal(&mut self, target: VrrTarget) -> Option<OutputVrrState> {
        if self.refused.is_some_and(|(at, _)| at != target) {
            self.refused = None;
        }
        self.refused.map(|(_, reason)| reason)
    }

    /// Returns whether the refusal is news, so each is logged once.
    fn refuse(&mut self, target: VrrTarget, reason: OutputVrrState) -> bool {
        let news = self.refused != Some((target, reason));
        self.refused = Some((target, reason));
        self.state = reason;
        news
    }

    /// Brings VRR in line with `wanted`. Returns whether `state` changed.
    pub(super) fn sync(
        &mut self,
        output: &str,
        wanted: bool,
        target: VrrTarget,
        control: &mut impl VrrControl,
    ) -> bool {
        let before = self.state;
        self.connector = Some(target.connector);
        self.sync_inner(output, wanted, target, control);
        self.state != before
    }

    fn sync_inner(
        &mut self,
        output: &str,
        wanted: bool,
        target: VrrTarget,
        control: &mut impl VrrControl,
    ) {
        if !wanted {
            if control.vrr_enabled() {
                match control.use_vrr(false) {
                    Ok(()) => info!(output, "variable refresh rate off"),
                    Err(error) => warn!(output, error, "could not turn vrr off"),
                }
            }
            self.state = if control.vrr_enabled() {
                OutputVrrState::Active
            } else {
                OutputVrrState::Off
            };
            return;
        }
        if let Some(reason) = self.refusal(target) {
            self.state = reason;
            return;
        }
        if control.vrr_enabled() {
            self.state = OutputVrrState::Active;
            return;
        }
        match control.vrr_capable() {
            Ok(true) => {}
            Ok(false) => {
                if self.refuse(target, OutputVrrState::NotCapable) {
                    warn!(
                        output,
                        "vrr requested, but the connector is not vrr_capable"
                    );
                }
                return;
            }
            Err(error) => {
                warn!(output, error, "could not read the connector's vrr support");
                self.state = OutputVrrState::NotCapable;
                return;
            }
        }
        // A modeset already pending (a new mode) takes VRR along with it.
        let modeset_pending = control.commit_pending();
        match control.use_vrr(true) {
            Ok(()) if !modeset_pending && control.commit_pending() => {
                if let Err(error) = control.use_vrr(false) {
                    warn!(
                        output,
                        error, "could not take back a vrr switch that needs a modeset"
                    );
                }
                if self.refuse(target, OutputVrrState::NeedsModeset) {
                    warn!(output, "vrr needs a modeset on this mode; leaving it off");
                }
            }
            Ok(()) => {
                info!(output, "variable refresh rate on");
                self.state = OutputVrrState::Active;
            }
            Err(error) => {
                if self.refuse(target, OutputVrrState::Rejected) {
                    warn!(
                        output,
                        error, "the driver refused vrr on this mode; leaving it off"
                    );
                }
            }
        }
    }

    /// A frame sent with VRR on `mode` was rejected and went out without it,
    /// and VRR stays off on that mode. Returns whether `state` changed.
    pub(super) fn frame_rejected(
        &mut self,
        output: &str,
        mode: impl Into<ModeKey>,
        error: &str,
    ) -> bool {
        let Some(connector) = self.connector else {
            return false;
        };
        let before = self.state;
        if self.refuse(VrrTarget::new(connector, mode), OutputVrrState::Rejected) {
            warn!(
                output,
                error, "a frame with vrr was rejected; sent it without vrr and left vrr off"
            );
        }
        self.state != before
    }
}

/// `VrrControl` over the `DrmCompositor` driving `connector`.
pub(super) struct DrmVrr<'a> {
    pub(super) compositor: &'a mut super::GbmDrmCompositor,
    pub(super) connector: connector::Handle,
}

impl VrrControl for DrmVrr<'_> {
    fn vrr_enabled(&self) -> bool {
        self.compositor.vrr_enabled()
    }

    fn vrr_capable(&self) -> Result<bool, String> {
        match self.compositor.vrr_supported(self.connector) {
            Ok(VrrSupport::Supported | VrrSupport::RequiresModeset) => Ok(true),
            Ok(VrrSupport::NotSupported) => Ok(false),
            Err(error) => Err(format!("{error:?}")),
        }
    }

    fn commit_pending(&self) -> bool {
        self.compositor.surface().commit_pending()
    }

    fn use_vrr(&mut self, vrr: bool) -> Result<(), String> {
        self.compositor
            .use_vrr(vrr)
            .map_err(|error| format!("{error:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        enabled: bool,
        capable: bool,
        pending: bool,
        /// `use_vrr(true)` passes only a modeset test.
        needs_modeset: bool,
        refuse: bool,
        calls: Vec<bool>,
    }

    impl VrrControl for Fake {
        fn vrr_enabled(&self) -> bool {
            self.enabled
        }
        fn vrr_capable(&self) -> Result<bool, String> {
            Ok(self.capable)
        }
        fn commit_pending(&self) -> bool {
            self.pending
        }
        fn use_vrr(&mut self, vrr: bool) -> Result<(), String> {
            self.calls.push(vrr);
            if vrr && self.refuse {
                return Err("TestFailed".into());
            }
            self.enabled = vrr;
            self.pending = vrr && self.needs_modeset;
            Ok(())
        }
    }

    fn mode(vrefresh: u32) -> ModeKey {
        ModeKey {
            size: (2560, 1440),
            vrefresh,
            clock: 0,
        }
    }

    fn target(vrefresh: u32) -> VrrTarget {
        let connector = connector::Handle::from(std::num::NonZeroU32::new(77).unwrap());
        VrrTarget::new(connector, mode(vrefresh))
    }

    fn capable() -> Fake {
        Fake {
            capable: true,
            ..Fake::default()
        }
    }

    #[test]
    fn flips_with_the_setting_and_reports_it() {
        let mut switch = VrrSwitch::default();
        let mut drm = capable();
        assert!(switch.sync("DP-1", true, target(144), &mut drm));
        assert_eq!(switch.state(), OutputVrrState::Active);
        assert!(!switch.sync("DP-1", true, target(144), &mut drm));
        assert!(switch.sync("DP-1", false, target(144), &mut drm));
        assert_eq!(switch.state(), OutputVrrState::Off);
        assert_eq!(drm.calls, [true, false]);
    }

    #[test]
    fn a_connector_without_vrr_is_not_capable_and_not_switched() {
        let mut switch = VrrSwitch::default();
        let mut drm = Fake::default();
        switch.sync("eDP-1", true, target(60), &mut drm);
        assert_eq!(switch.state(), OutputVrrState::NotCapable);
        assert!(drm.calls.is_empty());
    }

    #[test]
    fn a_refused_switch_is_not_tried_again_until_the_mode_changes() {
        let mut switch = VrrSwitch::default();
        let mut drm = Fake {
            refuse: true,
            ..capable()
        };
        for _ in 0..3 {
            switch.sync("DP-1", true, target(144), &mut drm);
            switch.sync("DP-1", false, target(144), &mut drm);
            switch.sync("DP-1", true, target(144), &mut drm);
        }
        assert_eq!(switch.state(), OutputVrrState::Rejected);
        assert_eq!(drm.calls, [true]);
        drm.refuse = false;
        switch.sync("DP-1", true, target(120), &mut drm);
        assert_eq!(switch.state(), OutputVrrState::Active);
        assert_eq!(drm.calls, [true, true]);
    }

    #[test]
    fn a_switch_that_needs_a_modeset_is_taken_back_and_left_off() {
        let mut switch = VrrSwitch::default();
        let mut drm = Fake {
            needs_modeset: true,
            ..capable()
        };
        switch.sync("eDP-1", true, target(120), &mut drm);
        assert_eq!(switch.state(), OutputVrrState::NeedsModeset);
        assert!(!drm.enabled && !drm.pending);
        switch.sync("eDP-1", false, target(120), &mut drm);
        assert_eq!(switch.state(), OutputVrrState::Off);
        switch.sync("eDP-1", true, target(120), &mut drm);
        assert_eq!(switch.state(), OutputVrrState::NeedsModeset);
        assert_eq!(drm.calls, [true, false]);
    }

    #[test]
    fn vrr_rides_a_modeset_already_pending() {
        let mut switch = VrrSwitch::default();
        let mut drm = Fake {
            needs_modeset: true,
            pending: true,
            ..capable()
        };
        switch.sync("DP-1", true, target(144), &mut drm);
        assert_eq!(switch.state(), OutputVrrState::Active);
    }

    #[test]
    fn a_rejected_frame_keeps_vrr_off_on_that_mode() {
        let mut switch = VrrSwitch::default();
        let mut drm = capable();
        switch.sync("DP-1", true, target(144), &mut drm);
        // The compositor sent the frame without VRR and cleared its flags.
        drm.enabled = false;
        assert!(switch.frame_rejected("DP-1", mode(144), "EINVAL"));
        assert!(!switch.sync("DP-1", true, target(144), &mut drm));
        assert_eq!(switch.state(), OutputVrrState::Rejected);
        assert_eq!(drm.calls, [true]);
    }
}
