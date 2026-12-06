//! Per-output offset of the shell's layer surfaces, so an OLED panel does not
//! burn in a bar or dock that never moves. The config moves the offset over
//! time; the Background layer (the wallpaper) and the windows stay put.
//!
//! The layer map keeps arranging surfaces as if there were no offset, so
//! exclusive zones and window layout do not change with it. Everything that
//! places a layer surface on screen, draws it or hits it reads its geometry
//! through [`layer_geometry`] instead of `LayerMap::layer_geometry`.

use std::sync::Mutex;

use smithay::{
    desktop::{LayerMap, LayerSurface},
    output::Output,
    utils::{Logical, Point, Rectangle},
    wayland::shell::wlr_layer::Layer,
};

struct OutputLayerDrift(Mutex<Point<i32, Logical>>);

/// The offset the config gave `output`'s layer surfaces.
pub fn output_layer_drift(output: &Output) -> Point<i32, Logical> {
    output
        .user_data()
        .get::<OutputLayerDrift>()
        .map_or_else(Point::default, |drift| *drift.0.lock().unwrap())
}

/// Moves `output`'s layer surfaces to `drift`. Says whether that changed it.
pub fn set_output_layer_drift(output: &Output, drift: Point<i32, Logical>) -> bool {
    let user_data = output.user_data();
    user_data.insert_if_missing_threadsafe(|| OutputLayerDrift(Mutex::new(Point::default())));
    let mut current = user_data
        .get::<OutputLayerDrift>()
        .unwrap()
        .0
        .lock()
        .unwrap();
    std::mem::replace(&mut *current, drift) != drift
}

/// How far surfaces on `layer` of `output` are drawn from where the layer map
/// puts them.
pub fn layer_kind_drift(output: &Output, layer: Layer) -> Point<i32, Logical> {
    match layer {
        Layer::Background => Point::default(),
        Layer::Bottom | Layer::Top | Layer::Overlay => output_layer_drift(output),
    }
}

/// Where `layer` shows on `output`, output-local: the layer map's geometry
/// moved by the drift. `map` is `output`'s.
pub fn layer_geometry(
    map: &LayerMap,
    output: &Output,
    layer: &LayerSurface,
) -> Option<Rectangle<i32, Logical>> {
    let mut geometry = map.layer_geometry(layer)?;
    geometry.loc += layer_kind_drift(output, layer.layer());
    Some(geometry)
}

/// The topmost surface on `kind` whose drawn bounds, popups included, hold the
/// output-local `point`.
pub fn layer_under<'a>(
    map: &'a LayerMap,
    output: &Output,
    kind: Layer,
    point: Point<f64, Logical>,
) -> Option<&'a LayerSurface> {
    map.layer_under(kind, point - layer_kind_drift(output, kind).to_f64())
}
