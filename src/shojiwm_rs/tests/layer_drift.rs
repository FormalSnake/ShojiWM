//! `COMPOSITOR.output.set_layer_drift` moves a layer surface where it is drawn
//! and where the pointer hits it, and leaves the Background layer and the
//! exclusive zone alone.

mod common;

use shojiwm_lib::backend::window::layer_surface_elements;
use shojiwm_rs::prelude::*;
use smithay::{
    backend::renderer::{element::Element, test::DummyRenderer},
    desktop::{LayerSurface, layer_map_for_output},
    output::Output,
    utils::{Point, Scale},
    wayland::shell::wlr_layer::Layer,
};
use wayland_client::protocol::{wl_compositor, wl_surface};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

fn setup() {}

fn output(session: &common::Session) -> Output {
    session.state.space.outputs().next().unwrap().clone()
}

fn layer_on(output: &Output, kind: Layer) -> LayerSurface {
    layer_map_for_output(output)
        .layers_on(kind)
        .next()
        .unwrap()
        .clone()
}

fn drawn_at(output: &Output, layer: &LayerSurface) -> Point<i32, smithay::utils::Physical> {
    layer_surface_elements(&mut DummyRenderer, output, layer, Scale::from(1.0), 1.0)[0]
        .geometry(Scale::from(1.0))
        .loc
}

fn map_wallpaper(session: &mut common::Session) -> wl_surface::WlSurface {
    let qh = session.queue.handle();
    let compositor: wl_compositor::WlCompositor = session.bind("wl_compositor", 1);
    let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = session.bind("zwlr_layer_shell_v1", 1);
    let surface = compositor.create_surface(&qh, ());
    let layer = shell.get_layer_surface(
        &surface,
        None,
        zwlr_layer_shell_v1::Layer::Background,
        "wallpaper".into(),
        &qh,
        (),
    );
    layer.set_anchor(
        zwlr_layer_surface_v1::Anchor::Top
            | zwlr_layer_surface_v1::Anchor::Bottom
            | zwlr_layer_surface_v1::Anchor::Left
            | zwlr_layer_surface_v1::Anchor::Right,
    );
    layer.set_exclusive_zone(-1);
    surface.commit();
    session.roundtrip();
    session.attach_buffer(&surface, 1024, 768);
    surface
}

fn drift(session: &mut common::Session, x: i32, y: i32) {
    COMPOSITOR.output.set_layer_drift("TEST-1", x, y);
    session.state.drain_runtime_host_messages();
}

#[test]
fn a_drifted_layer_is_drawn_and_hit_at_its_offset() {
    let mut session = common::Session::new(setup);
    map_wallpaper(&mut session);
    let (bar, layer) =
        session.map_keyboard_layer("bar", zwlr_layer_surface_v1::KeyboardInteractivity::None);
    layer.set_exclusive_zone(40);
    bar.commit();
    session.roundtrip();
    let output = output(&session);
    let bar_layer = layer_on(&output, Layer::Top);
    let wallpaper = layer_on(&output, Layer::Background);
    let zone = layer_map_for_output(&output).non_exclusive_zone();
    assert_eq!(drawn_at(&output, &bar_layer), (0, 0).into());

    drift(&mut session, 3, -2);

    assert_eq!(drawn_at(&output, &bar_layer), (3, -2).into());
    assert_eq!(drawn_at(&output, &wallpaper), (0, 0).into());
    assert_eq!(layer_map_for_output(&output).non_exclusive_zone(), zone);

    let (hit, origin) = session.state.surface_under((10.0, 10.0).into()).unwrap();
    assert_eq!(hit, *bar_layer.wl_surface());
    assert_eq!(origin, (3.0, -2.0).into());
    // Left of the moved bar and below it the wallpaper is hit instead.
    for point in [(1.0, 10.0), (500.0, 38.5)] {
        let (hit, origin) = session.state.surface_under(point.into()).unwrap();
        assert_eq!(hit, *wallpaper.wl_surface(), "{point:?}");
        assert_eq!(origin, (0.0, 0.0).into());
    }
    assert_eq!(
        session.state.layer_surface_under((10.0, 10.0).into()),
        Some(bar_layer.clone())
    );
    assert_eq!(
        session.state.layer_surface_under((1.0, 10.0).into()),
        Some(wallpaper.clone())
    );
}
