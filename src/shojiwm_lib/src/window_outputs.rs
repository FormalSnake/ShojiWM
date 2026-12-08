//! Which outputs a window enters (`wl_surface.enter`).
//!
//! Smithay's space enters a window on every output its rectangle overlaps. A
//! managed window the config placed on some outputs (`visibleOutputs`) can still
//! overlap another one, a window of a scrolling layout parked past its output's
//! edge for one, and a client that takes its scale from the outputs it is on
//! then renders for the wrong one. Such a window enters only the outputs it was
//! placed on. Smithay's rule still holds for the rest.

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

impl ShojiWM {
    /// `space.refresh()`, with a declared window entering only its outputs.
    /// It must not enter another even for one flush: xwayland-satellite moves
    /// an X window to the origin of each output it enters, and Wine then takes
    /// a game for one on that output.
    pub fn refresh_space(&mut self) {
        let names: Vec<String> = self.space.outputs().map(|output| output.name()).collect();
        let decorations = &self.window_decorations;
        self.space.refresh_with(|window, output| {
            let declared = decorations
                .get(window)
                .and_then(|decoration| decoration.managed_window.visible_outputs.as_deref());
            declared_entry(declared, &names, &output.name()).unwrap_or(true)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{desktop::Space, output::Output};

    fn output(name: &str) -> Output {
        let output = Output::new(
            name.into(),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: String::new(),
            },
        );
        output.change_current_state(
            Some(smithay::output::Mode {
                size: (100, 100).into(),
                refresh: 60000,
            }),
            None,
            None,
            None,
        );
        output
    }

    #[test]
    fn a_window_over_an_undeclared_output_never_enters_it() {
        let client = crate::presentation_test_client::TestClient::new();
        let window = client.window();
        let (a, b) = (output("A"), output("B"));
        let mut space = Space::default();
        space.map_output(&a, (0, 0));
        space.map_output(&b, (100, 0));
        let existing = names(&["A", "B"]);
        let mut declared = names(&["A"]);
        let refresh = |space: &mut Space<_>, declared: &[String]| {
            space.refresh_with(|_, output| {
                declared_entry(Some(declared), &existing, &output.name()).unwrap_or(true)
            })
        };
        for x in [50, 60, 70] {
            space.map_element(window.clone(), (x, 0), false);
            refresh(&mut space, &declared);
            assert_eq!(space.outputs_for_element(&window), vec![a.clone()]);
        }
        declared.push("B".into());
        refresh(&mut space, &declared);
        let mut on = space.outputs_for_element(&window);
        on.sort_by_key(|output| output.name());
        assert_eq!(on, vec![a, b]);
    }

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
