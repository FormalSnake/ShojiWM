//! What a locked session shows on an output whose frame failed.
//!
//! A dropped frame leaves the last one on screen. Once the output has shown a
//! frame drawn under the lock, that is the lock; before, it can be the
//! unlocked desktop, so the output is switched off instead and stays dark
//! until a frame drawn under the lock presents.

/// Whether a failed frame has to switch its output off.
pub fn blank_after_failure(locked: bool, lock_frame_shown: bool) -> bool {
    locked && !lock_frame_shown
}

/// Whether an output shows nothing from before the lock of `generation`: its
/// CRTC is off, or a frame drawn under that lock has presented. The locker
/// hears the session is locked once every output does.
pub fn shows_only_the_lock(cleared: bool, shown_generation: u64, generation: u64) -> bool {
    cleared || shown_generation == generation
}

/// Whether an output switched off for the lock goes back on for the next frame. Not
/// before the flip in flight completes (`frame_finish` switches it off), and not while
/// the swapchain allocation retry skips its frames: switched on with no frame to show,
/// it would stop counting as dark for the locker.
pub fn power_on_for_next_frame(cleared: bool, redraw_blocked: bool) -> bool {
    cleared && !redraw_blocked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_frame_before_the_lock_has_shown_blanks_the_output() {
        assert!(blank_after_failure(true, false));
    }

    #[test]
    fn a_failed_frame_leaves_a_lock_frame_or_an_unlocked_session_alone() {
        assert!(!blank_after_failure(true, true));
        assert!(!blank_after_failure(false, false));
        assert!(!blank_after_failure(false, true));
    }

    #[test]
    fn a_blanked_output_stays_off_until_it_can_draw_a_frame() {
        assert!(power_on_for_next_frame(true, false));
        assert!(!power_on_for_next_frame(true, true));
        assert!(!power_on_for_next_frame(false, false));
    }

    #[test]
    fn an_output_counts_for_the_lock_once_dark_or_showing_this_lock() {
        assert!(shows_only_the_lock(true, 0, 2));
        assert!(shows_only_the_lock(false, 2, 2));
        assert!(!shows_only_the_lock(false, 1, 2));
        assert!(!shows_only_the_lock(false, 0, 1));
    }
}
