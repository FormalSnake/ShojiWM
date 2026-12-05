use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Offscreen, Renderer, Texture,
            damage::OutputDamageTracker,
            element::Element,
            element::texture::TextureRenderElement,
            element::{RenderElement, RenderElementStates},
            gles::{GlesError, GlesRenderer, GlesTexture},
            ContextId,
            utils::DamageBag,
        },
    },
    output::OutputModeSource,
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform},
};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use crate::{
    backend::visual::window_visual_state,
    ssd::{LogicalRect, WindowDecorationState, WindowTransform},
};

#[derive(Debug, Clone)]
pub struct LiveWindowSnapshot {
    pub id: smithay::backend::renderer::element::Id,
    pub texture: GlesTexture,
    /// The renderer `texture` belongs to; no other may draw or bind it.
    pub context: ContextId<GlesTexture>,
    pub rect: LogicalRect,
    pub z_index: usize,
    pub has_client_content: bool,
    pub scene_signature: u64,
    pub render_states: RenderElementStates,
    pub damage: Arc<Mutex<DamageBag<i32, Buffer>>>,
}

#[derive(Debug, Clone)]
pub struct ClosingWindowSnapshot {
    pub window_id: String,
    pub live: LiveWindowSnapshot,
    /// The window's snapshots taken by the other GPUs' renderers, for its outputs there.
    /// `live.rect` is the one kept current.
    pub other_gpus: Vec<LiveWindowSnapshot>,
    pub decoration: WindowDecorationState,
    pub transform: WindowTransform,
    /// Compositor clock time (ms) at which this snapshot was promoted into
    /// `closing_window_snapshots`. Kept for watchdog logging.
    pub promoted_at_ms: u64,
    /// Compositor clock time (ms) after which the closing-snapshot watchdog
    /// may force-finalize this entry. The normal finalize path relies on the
    /// TS runtime completing the close handshake (`finalizeClose` from the
    /// `closePoll` timer that `startClose` arms); that chain breaks when the
    /// isolate is replaced mid-animation (config hot reload) or the config
    /// throws during the close — the entry, and its `GlesTexture`, would then
    /// be retained forever. The deadline is derived from the duration the
    /// config itself declared via `window.setCloseAnimationDuration(...)`
    /// (duration × 2 + margin), so arbitrarily long user-authored close
    /// animations are never cut short by a fixed global timeout, while a
    /// stalled entry is still reclaimed shortly after its own declared
    /// length. Entries whose duration is unknown fall back to a generous
    /// constant.
    pub finalize_deadline_ms: u64,
    /// True once a native managed-window animation (the
    /// `scheduleCloseAnimation` path) has run to completion on this closing
    /// snapshot. From that point `transform` holds the close animation's
    /// final state (typically opacity 0) and must never be overwritten by a
    /// later TS re-evaluation's *static* transform — that transform is the
    /// window's normal-life state (opacity 1), so adopting it would flash
    /// the closing window back to full opacity for the frame(s) between
    /// animation completion and `FinalizeClose`.
    pub native_animation_completed: bool,
}

impl ClosingWindowSnapshot {
    /// The snapshot `context` can draw, at the current rect; `None` when the window had none
    /// on that GPU.
    pub fn live_for(&self, context: &ContextId<GlesTexture>) -> Option<LiveWindowSnapshot> {
        if self.live.context == *context {
            return Some(self.live.clone());
        }
        let mut live = self
            .other_gpus
            .iter()
            .find(|snapshot| snapshot.context == *context)?
            .clone();
        live.rect = self.live.rect;
        Some(live)
    }
}

/// The window snapshots of one GL context while another context's are in
/// `ShojiWM::live_window_snapshots` and its siblings.
#[derive(Debug, Default)]
pub struct ParkedWindowSnapshots {
    live: HashMap<String, LiveWindowSnapshot>,
    live_trackers: HashMap<String, OutputDamageTracker>,
    complete: HashMap<String, LiveWindowSnapshot>,
    complete_trackers: HashMap<String, OutputDamageTracker>,
    dirty: HashSet<String>,
}

impl ParkedWindowSnapshots {
    fn forget(&mut self, window_id: &str) {
        self.live.remove(window_id);
        self.live_trackers.remove(window_id);
        self.complete.remove(window_id);
        self.complete_trackers.remove(window_id);
        self.dirty.remove(window_id);
    }
}

impl crate::state::ShojiWM {
    /// Puts `context`'s window snapshots in `live_window_snapshots` and its siblings, parking
    /// the ones there. Every renderer calls it before it reads or captures a snapshot.
    pub fn activate_window_snapshots(&mut self, context: &ContextId<GlesTexture>) {
        if self.window_snapshots_context.as_ref() == Some(context) {
            return;
        }
        let incoming = self
            .parked_window_snapshots
            .iter()
            .position(|(parked, _)| parked == context)
            .map(|index| self.parked_window_snapshots.swap_remove(index).1)
            .unwrap_or_default();
        let outgoing = ParkedWindowSnapshots {
            live: std::mem::replace(&mut self.live_window_snapshots, incoming.live),
            live_trackers: std::mem::replace(
                &mut self.live_window_snapshot_trackers,
                incoming.live_trackers,
            ),
            complete: std::mem::replace(&mut self.complete_window_snapshots, incoming.complete),
            complete_trackers: std::mem::replace(
                &mut self.complete_window_snapshot_trackers,
                incoming.complete_trackers,
            ),
            dirty: std::mem::replace(&mut self.snapshot_dirty_window_ids, incoming.dirty),
        };
        if let Some(previous) = self.window_snapshots_context.replace(context.clone()) {
            self.parked_window_snapshots.push((previous, outgoing));
        }
    }

    /// Drops the parked contexts' snapshots of a window; callers drop the active ones.
    pub fn forget_parked_window_snapshots(&mut self, window_id: &str) {
        for (_, parked) in &mut self.parked_window_snapshots {
            parked.forget(window_id);
        }
    }

    /// Drops a window's live snapshot, and its tracker, in every context.
    pub fn forget_live_window_snapshots(&mut self, window_id: &str) {
        self.live_window_snapshots.remove(window_id);
        self.live_window_snapshot_trackers.remove(window_id);
        for (_, parked) in &mut self.parked_window_snapshots {
            parked.live.remove(window_id);
            parked.live_trackers.remove(window_id);
        }
    }

    /// Every context's live and complete window snapshots.
    pub fn all_window_snapshots(&self) -> impl Iterator<Item = &LiveWindowSnapshot> {
        self.live_window_snapshots
            .values()
            .chain(self.complete_window_snapshots.values())
            .chain(
                self.parked_window_snapshots
                    .iter()
                    .flat_map(|(_, parked)| parked.live.values().chain(parked.complete.values())),
            )
    }

    /// Marks a window's snapshots stale on the parked contexts too; callers mark the active
    /// ones.
    pub fn mark_parked_window_snapshots_dirty(&mut self, window_id: &str) {
        for (_, parked) in &mut self.parked_window_snapshots {
            parked.dirty.insert(window_id.to_owned());
        }
    }

    /// Takes a window's live snapshot out of every context, the active one first.
    pub fn take_window_live_snapshots(&mut self, window_id: &str) -> Vec<LiveWindowSnapshot> {
        let mut snapshots = Vec::new();
        snapshots.extend(self.live_window_snapshots.remove(window_id));
        for (_, parked) in &mut self.parked_window_snapshots {
            snapshots.extend(parked.live.remove(window_id));
        }
        snapshots
    }

    /// Puts live snapshots taken by `take_window_live_snapshots` back where they came from.
    pub fn restore_window_live_snapshots(
        &mut self,
        window_id: &str,
        snapshots: Vec<LiveWindowSnapshot>,
    ) {
        for snapshot in snapshots {
            match self
                .parked_window_snapshots
                .iter_mut()
                .find(|(context, _)| *context == snapshot.context)
            {
                Some((_, parked)) => parked.live.insert(window_id.to_owned(), snapshot),
                None => self
                    .live_window_snapshots
                    .insert(window_id.to_owned(), snapshot),
            };
        }
    }

    /// Drops what the window snapshots of a renderer that is going away hold.
    pub fn forget_window_snapshots_of(&mut self, context: &ContextId<GlesTexture>) {
        self.parked_window_snapshots
            .retain(|(parked, _)| parked != context);
        if self.window_snapshots_context.as_ref() == Some(context) {
            self.window_snapshots_context = None;
            self.live_window_snapshots.clear();
            self.live_window_snapshot_trackers.clear();
            self.complete_window_snapshots.clear();
            self.complete_window_snapshot_trackers.clear();
            self.snapshot_dirty_window_ids.clear();
        }
        for closing in self.closing_window_snapshots.values_mut() {
            closing
                .other_gpus
                .retain(|snapshot| snapshot.context != *context);
        }
    }
}

pub fn retarget_snapshot_rect(snapshot: &mut LiveWindowSnapshot, rect: LogicalRect) -> bool {
    if snapshot.rect.width != rect.width || snapshot.rect.height != rect.height {
        return false;
    }
    snapshot.rect = rect;
    true
}

pub fn capture_snapshot<E: RenderElement<GlesRenderer>>(
    renderer: &mut GlesRenderer,
    existing: Option<LiveWindowSnapshot>,
    tracker: &mut OutputDamageTracker,
    rect: LogicalRect,
    z_index: usize,
    has_client_content: bool,
    scale: Scale<f64>,
    elements: &[E],
) -> Result<Option<LiveWindowSnapshot>, GlesError> {
    if rect.width <= 0 || rect.height <= 0 {
        return Ok(None);
    }

    let physical =
        Rectangle::<i32, Logical>::new(Point::from((0, 0)), (rect.width, rect.height).into())
            .to_physical_precise_round(scale);
    if physical.size.w <= 0 || physical.size.h <= 0 {
        return Ok(None);
    }

    let existing = existing.filter(|existing| existing.context == renderer.context_id());
    let mut snapshot = if let Some(existing) = existing {
        let LiveWindowSnapshot {
            id,
            texture,
            context,
            scene_signature,
            damage,
            ..
        } = existing;
        if texture.size().w == physical.size.w && texture.size().h == physical.size.h {
            LiveWindowSnapshot {
                id,
                texture,
                context,
                rect,
                z_index,
                has_client_content,
                scene_signature,
                render_states: RenderElementStates::default(),
                damage,
            }
        } else {
            LiveWindowSnapshot {
                id,
                texture: Offscreen::<GlesTexture>::create_buffer(
                    renderer,
                    Fourcc::Abgr8888,
                    (physical.size.w, physical.size.h).into(),
                )?,
                context,
                rect,
                z_index,
                has_client_content,
                scene_signature,
                render_states: RenderElementStates::default(),
                damage, // preserve existing DamageBag so commit counter advances past stored value
            }
        }
    } else {
        LiveWindowSnapshot {
            id: smithay::backend::renderer::element::Id::new(),
            texture: Offscreen::<GlesTexture>::create_buffer(
                renderer,
                Fourcc::Abgr8888,
                (physical.size.w, physical.size.h).into(),
            )?,
            context: renderer.context_id(),
            rect,
            z_index,
            has_client_content,
            scene_signature: 0,
            render_states: RenderElementStates::default(),
            damage: Arc::new(Mutex::new(DamageBag::new(4))),
        }
    };

    snapshot.rect = rect;
    snapshot.z_index = z_index;
    snapshot.has_client_content = has_client_content;

    // Always redraw the whole texture (age 0); the tracker is kept only for its size and
    // scale. Incremental redraw (age 1) left scaled windows partly or entirely empty while
    // they moved: the texture can be a fresh one (first capture, a size change, or an
    // `existing` snapshot whose texture another capture replaced) that holds none of the
    // tracker's previous content, and clipped client surfaces, drawn shifted into capture
    // space, were not redrawn into damage their clip did not match there.
    let size_matches = matches!(
        tracker.mode(),
        OutputModeSource::Static { size, scale: tracker_scale, .. }
            if *size == physical.size && *tracker_scale == Scale::from(scale.x)
    );
    if !size_matches {
        *tracker = OutputDamageTracker::new(physical.size, scale.x, Transform::Normal);
    }
    let age = 0;

    let mut framebuffer = renderer.bind(&mut snapshot.texture)?;
    let render_output_result = tracker
        .render_output(
            renderer,
            &mut framebuffer,
            age,
            elements,
            [0.0, 0.0, 0.0, 0.0],
        )
        .map_err(|_| GlesError::FramebufferBindingError)?;

    snapshot.render_states = render_output_result.states;

    // Eagerly collect the damage rects so the borrow of `tracker` ends here, before
    // framebuffer is dropped.
    let buffer_damage: Option<Vec<Rectangle<i32, Buffer>>> =
        render_output_result.damage.map(|rects| {
            rects
                .iter()
                .map(|r| {
                    Rectangle::<i32, Buffer>::new(
                        Point::from((r.loc.x, r.loc.y)),
                        (r.size.w, r.size.h).into(),
                    )
                })
                .collect()
        });

    drop(framebuffer);

    if let Some(rects) = buffer_damage {
        if !rects.is_empty() {
            let mut damage = snapshot
                .damage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = damage.current_commit();
            damage.add(rects.iter().copied());
            let after = damage.current_commit();
            if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
                tracing::info!(
                    commit_before = ?before,
                    commit_after = ?after,
                    damage_rect_count = rects.len(),
                    age,
                    "transform snapshot capture damage added"
                );
            }
        } else if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
            let commit = snapshot
                .damage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .current_commit();
            tracing::info!(
                commit = ?commit,
                age,
                "transform snapshot capture: empty damage rects (no visual change)"
            );
        }
    } else if crate::env_flag!("SHOJI_TRANSFORM_SNAPSHOT_DEBUG") {
        let commit = snapshot
            .damage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_commit();
        tracing::info!(
            commit = ?commit,
            "transform snapshot capture skipped (no render damage)"
        );
    }

    Ok(Some(snapshot))
}

pub fn duplicate_snapshot(
    renderer: &mut GlesRenderer,
    source: &LiveWindowSnapshot,
) -> Result<LiveWindowSnapshot, GlesError> {
    let size = source.texture.size();
    let mut duplicated = LiveWindowSnapshot {
        id: smithay::backend::renderer::element::Id::new(),
        texture: Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, size)?,
        context: renderer.context_id(),
        rect: source.rect,
        z_index: source.z_index,
        has_client_content: source.has_client_content,
        scene_signature: source.scene_signature,
        render_states: source.render_states.clone(),
        damage: Arc::new(Mutex::new(DamageBag::new(4))),
    };

    let element = TextureRenderElement::from_static_texture(
        smithay::backend::renderer::element::Id::new(),
        renderer.context_id(),
        Point::<f64, Physical>::from((0.0, 0.0)),
        source.texture.clone(),
        1,
        Transform::Normal,
        Some(1.0),
        None,
        None,
        None,
        smithay::backend::renderer::element::Kind::Unspecified,
    );

    let mut framebuffer = renderer.bind(&mut duplicated.texture)?;
    let mut damage_tracker = OutputDamageTracker::new((size.w, size.h), 1.0, Transform::Normal);
    let _ = damage_tracker
        .render_output(
            renderer,
            &mut framebuffer,
            0,
            &[element],
            [0.0, 0.0, 0.0, 0.0],
        )
        .map_err(|_| GlesError::FramebufferBindingError)?;
    drop(framebuffer);
    {
        let mut damage = duplicated
            .damage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        damage.add([Rectangle::from_size(duplicated.texture.size())]);
    }

    Ok(duplicated)
}

pub fn render_element_scene_signature<E: Element>(elements: &[E], scale: Scale<f64>) -> u64 {
    let mut hasher = crate::backend::signature::SignatureHasher::default();
    elements.len().hash(&mut hasher);
    for element in elements {
        element.id().hash(&mut hasher);
        crate::backend::signature::hash_debug(&mut hasher, &element.current_commit());
        let geometry = element.geometry(scale);
        (
            geometry.loc.x,
            geometry.loc.y,
            geometry.size.w,
            geometry.size.h,
        )
            .hash(&mut hasher);
        crate::backend::signature::hash_debug(&mut hasher, &element.src());
        // Captured pixels can change (alpha, source transform) without a new client commit.
        element.alpha().to_bits().hash(&mut hasher);
        crate::backend::signature::hash_debug(&mut hasher, &element.transform());
    }
    hasher.finish()
}

pub fn closing_snapshot_element(
    renderer: &GlesRenderer,
    snapshot: &ClosingWindowSnapshot,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> Option<TextureRenderElement<GlesTexture>> {
    if snapshot.live.context != renderer.context_id() {
        return None;
    }
    let transformed =
        crate::backend::visual::transformed_root_rect(snapshot.live.rect, snapshot.transform);
    let transformed_rect = Rectangle::new(
        Point::from((transformed.x, transformed.y)),
        (transformed.width, transformed.height).into(),
    );
    transformed_rect.intersection(output_geo)?;

    let visual = window_visual_state(snapshot.live.rect, snapshot.transform, output_geo, scale);
    let location: Point<i32, smithay::utils::Physical> =
        (Point::from((snapshot.live.rect.x, snapshot.live.rect.y)) - output_geo.loc)
            .to_f64()
            .to_physical_precise_round(scale);
    let location = location.to_f64();
    let src = Some(Rectangle::from_size(
        (
            snapshot.live.texture.size().w as f64,
            snapshot.live.texture.size().h as f64,
        )
            .into(),
    ));
    let damage_snapshot = snapshot
        .live
        .damage
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .snapshot();

    Some(TextureRenderElement::from_texture_with_damage(
        snapshot.live.id.clone(),
        renderer.context_id(),
        location,
        snapshot.live.texture.clone(),
        1,
        Transform::Normal,
        Some(visual.opacity),
        src,
        Some((snapshot.live.rect.width, snapshot.live.rect.height).into()),
        None,
        damage_snapshot,
        smithay::backend::renderer::element::Kind::Unspecified,
    ))
}

pub fn live_snapshot_element(
    renderer: &GlesRenderer,
    snapshot: &LiveWindowSnapshot,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Option<TextureRenderElement<GlesTexture>> {
    if snapshot.context != renderer.context_id() {
        return None;
    }
    let rect = Rectangle::new(
        Point::from((snapshot.rect.x, snapshot.rect.y)),
        (snapshot.rect.width, snapshot.rect.height).into(),
    );
    rect.intersection(output_geo)?;

    let location: Point<i32, smithay::utils::Physical> =
        (Point::from((snapshot.rect.x, snapshot.rect.y)) - output_geo.loc)
            .to_f64()
            .to_physical_precise_round(scale);
    let location = location.to_f64();
    let src = Some(Rectangle::from_size(
        (
            snapshot.texture.size().w as f64,
            snapshot.texture.size().h as f64,
        )
            .into(),
    ));
    let damage_snapshot = snapshot
        .damage
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .snapshot();

    Some(TextureRenderElement::from_texture_with_damage(
        snapshot.id.clone(),
        renderer.context_id(),
        location,
        snapshot.texture.clone(),
        1,
        Transform::Normal,
        Some(alpha),
        src,
        Some((snapshot.rect.width, snapshot.rect.height).into()),
        None,
        damage_snapshot,
        smithay::backend::renderer::element::Kind::Unspecified,
    ))
}
