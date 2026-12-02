//! A keyboard-shortcuts-inhibit-v1 inhibitor is active as soon as the client
//! asks for it, reaches the config as the window's `shortcuts_inhibited`,
//! is turned off and on again by `set_shortcuts_inhibited`, and goes with
//! the inhibitor.

mod common;

use std::cell::RefCell;

use shojiwm_rs::prelude::*;
use wayland_client::{Connection, Dispatch, QueueHandle, protocol::wl_seat};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
};

thread_local! {
    /// The inhibitor's events as the client saw them: true for `active`.
    static ACTIVE: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
}

fn setup() {
    COMPOSITOR.window.composition(|_| ClientWindow::new());
    set_interval(1.0, || {});
}

fn client_saw() -> Option<bool> {
    ACTIVE.with(|seen| seen.borrow().last().copied())
}

#[test]
fn an_inhibitor_is_active_at_once_and_reaches_the_config() {
    let mut session = common::Session::new(setup);
    let qh = session.queue.handle();
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 =
        session.bind("zwp_keyboard_shortcuts_inhibit_manager_v1", 1);
    let seat: wl_seat::WlSeat = session.bind("wl_seat", 1);
    let surface = session.map_toplevel_with_buffer("vm", 200, 200);
    session.state.refresh_window_decorations().unwrap();
    let window = COMPOSITOR.window.list()[0];
    assert!(!window.shortcuts_inhibited().get_untracked());

    let inhibitor = manager.inhibit_shortcuts(&surface, &seat, &qh, ());
    session.roundtrip();
    session.state.refresh_window_decorations().unwrap();
    assert_eq!(client_saw(), Some(true));
    assert!(window.shortcuts_inhibited().get_untracked());
    let mapped = session.state.space.elements().next().cloned().unwrap();
    assert!(session.state.snapshot_window(&mapped).shortcuts_inhibited);

    window.set_shortcuts_inhibited(false);
    session.roundtrip();
    session.state.refresh_window_decorations().unwrap();
    assert_eq!(client_saw(), Some(false));
    assert!(!window.shortcuts_inhibited().get_untracked());

    window.set_shortcuts_inhibited(true);
    session.roundtrip();
    session.state.refresh_window_decorations().unwrap();
    assert_eq!(client_saw(), Some(true));
    assert!(window.shortcuts_inhibited().get_untracked());

    inhibitor.destroy();
    session.roundtrip();
    session.state.refresh_window_decorations().unwrap();
    assert!(!window.shortcuts_inhibited().get_untracked());
    // With no inhibitor there is nothing to turn on.
    window.set_shortcuts_inhibited(true);
    session.roundtrip();
    session.state.refresh_window_decorations().unwrap();
    assert!(!window.shortcuts_inhibited().get_untracked());
}

impl Dispatch<ZwpKeyboardShortcutsInhibitManagerV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitManagerV1,
        _: <ZwpKeyboardShortcutsInhibitManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for common::Client {
    fn event(
        _: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let active = matches!(event, zwp_keyboard_shortcuts_inhibitor_v1::Event::Active);
        ACTIVE.with(|seen| seen.borrow_mut().push(active));
    }
}
