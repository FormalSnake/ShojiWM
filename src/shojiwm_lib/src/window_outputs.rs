//! Which outputs a window enters (`wl_surface.enter`).
//!
//! Smithay's space enters a window on every output its rectangle overlaps. A
//! managed window the config placed on some outputs (`visibleOutputs`) can still
//! overlap another one, a window of a scrolling layout parked past its output's
//! edge for one, and a client that takes its scale from the outputs it is on
//! then renders for the wrong one. Such a window enters only the outputs it was
//! placed on. Smithay's rule still holds for the rest.

use std::cell::RefCell;

use smithay::{
    desktop::{Window, space::SpaceElement},
    output::{Output, WeakOutput},
    utils::Rectangle,
};

use crate::state::ShojiWM;

/// Whether a window enters `output`. `None` leaves it to overlap: no outputs
/// were declared, or none of them exist any more.
pub fn declared_entry(
    declared: Option<&[String]>,
    existing: &[String],
    output: &str,
) -> Option<bool> {
    let declared = declared?;
    if !declared.iter().any(|name| existing.contains(name)) {
        return None;
    }
    Some(declared.iter().any(|name| name == output))
}

/// The outputs `apply_declared_window_outputs` made a window leave.
#[derive(Default)]
struct LeftOutputs(RefCell<Vec<WeakOutput>>);

impl ShojiWM {
    /// Runs after `space.refresh()`, which re-enters a window on an output whose
    /// overlap changed, so a window moving over an output it was not placed on is
    /// left again in the same flush.
    pub fn apply_declared_window_outputs(&mut self) {
        let outputs: Vec<(Output, Rectangle<i32, smithay::utils::Logical>)> = self
            .space
            .outputs()
            .filter_map(|output| Some((output.clone(), self.space.output_geometry(output)?)))
            .collect();
        let names: Vec<String> = outputs.iter().map(|(output, _)| output.name()).collect();
        let windows: Vec<Window> = self.space.elements().cloned().collect();
        for window in windows {
            let Some(declared) = self
                .window_decorations
                .get(&window)
                .and_then(|decoration| decoration.managed_window.visible_outputs.as_deref())
            else {
                continue;
            };
            let Some(bbox) = self.space.element_bbox(&window) else {
                continue;
            };
            for (output, geometry) in &outputs {
                match declared_entry(Some(declared), &names, &output.name()) {
                    None => {}
                    Some(true) => {
                        // Entered again once declared there: smithay only enters on an
                        // overlap that changed.
                        let was_left =
                            window.user_data().get::<LeftOutputs>().is_some_and(|left| {
                                let mut left = left.0.borrow_mut();
                                let before = left.len();
                                left.retain(|weak| weak != output);
                                left.len() != before
                            });
                        if was_left && let Some(mut overlap) = geometry.intersection(bbox) {
                            overlap.loc -= bbox.loc;
                            window.output_enter(output, overlap);
                        }
                    }
                    Some(false) => {
                        window.output_leave(output);
                        window.user_data().insert_if_missing(LeftOutputs::default);
                        if let Some(left) = window.user_data().get::<LeftOutputs>() {
                            let mut left = left.0.borrow_mut();
                            left.retain(WeakOutput::is_alive);
                            if !left.iter().any(|weak| weak == output) {
                                left.push(output.downgrade());
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn an_undeclared_window_follows_overlap() {
        assert_eq!(
            declared_entry(None, &names(&["DP-1", "DP-2"]), "DP-2"),
            None
        );
    }

    #[test]
    fn a_declared_window_enters_only_its_outputs() {
        let existing = names(&["DP-1", "DP-2"]);
        let declared = names(&["DP-1"]);
        assert_eq!(
            declared_entry(Some(&declared), &existing, "DP-1"),
            Some(true)
        );
        assert_eq!(
            declared_entry(Some(&declared), &existing, "DP-2"),
            Some(false)
        );
    }

    #[test]
    fn outputs_that_are_gone_leave_it_to_overlap() {
        let existing = names(&["DP-2"]);
        assert_eq!(
            declared_entry(Some(&names(&["DP-1"])), &existing, "DP-2"),
            None
        );
        assert_eq!(declared_entry(Some(&[]), &existing, "DP-2"), None);
    }

    #[test]
    fn one_declared_output_that_exists_is_enough() {
        let existing = names(&["DP-2", "eDP-1"]);
        let declared = names(&["DP-1", "DP-2"]);
        assert_eq!(
            declared_entry(Some(&declared), &existing, "DP-2"),
            Some(true)
        );
        assert_eq!(
            declared_entry(Some(&declared), &existing, "eDP-1"),
            Some(false)
        );
    }
}
