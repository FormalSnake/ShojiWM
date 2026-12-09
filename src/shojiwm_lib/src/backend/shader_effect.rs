use std::cell::{Cell, RefCell};
use std::{
    cmp::max,
    collections::{HashMap, HashSet, VecDeque},
    ffi::{CStr, CString},
    fs,
    io::Cursor,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use png::ColorType;
use resvg::{tiny_skia, usvg};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ContextId, ExportMem, Frame as _, FrameContext as _, ImportMem, Offscreen,
            Renderer, Texture,
            damage::OutputDamageTracker,
            element::texture::TextureRenderElement,
            element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
            gles::{
                GlesError, GlesFrame, GlesPixelProgram, GlesRenderer, GlesTexProgram, GlesTexture,
                Uniform, UniformName, ffi, link_program,
            },
            utils::{CommitCounter, OpaqueRegions},
        },
    },
    utils::{
        Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap,
    },
};
use tracing::{info, warn};

use crate::backend::visual::{PreciseLogicalRect, SnappedLogicalRect};
use crate::ssd::{
    BlendMode, CompiledEffect, EffectInput, EffectInvalidationPolicy, EffectStage,
    EffectStateResizePolicy, EffectStateTexture, EffectStateTextureFormat, LogicalRect, NoiseKind,
    NoiseStage, ShaderModule, ShaderStage, ShaderUniformValue,
};

#[derive(Debug, Clone)]
pub struct CachedShaderEffect {
    pub owner_node_id: Option<String>,
    pub stable_key: String,
    pub order: usize,
    pub rect: LogicalRect,
    pub rect_precise: Option<PreciseLogicalRect>,
    pub shader: CompiledEffect,
    pub clip_rect: Option<LogicalRect>,
    pub clip_radius: i32,
    pub clip_rect_precise: Option<PreciseLogicalRect>,
    pub clip_radius_precise: Option<f32>,
    /// The node's shape for `EffectContext`, in layout pixels.
    pub node_shape: NodeEffectShape,
}

/// A decoration node's shape as the layout resolved it (physical pixels at
/// `layout_scale`), handed to its effect as `EffectContext` frame data.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NodeEffectShape {
    pub layout_scale: f64,
    /// top-left, top-right, bottom-right, bottom-left.
    pub radius: [i32; 4],
    /// top, right, bottom, left.
    pub border: [i32; 4],
    /// The clip ShojiWM applies, relative to the node's top-left:
    /// (x, y, width, height) and its corner radii.
    pub clip: Option<([i32; 4], [i32; 4])>,
}

impl NodeEffectShape {
    /// The frame for a working texture at `texture_scale` physical pixels per
    /// logical pixel, whose frame rect is `rect` (`None` = the content rect).
    pub fn effect_frame(
        &self,
        rect: Option<Rectangle<i32, Buffer>>,
        texture_scale: f64,
    ) -> EffectFrame {
        let texture_scale = texture_scale.abs().max(0.0001);
        let ratio = if self.layout_scale > 0.0 {
            (texture_scale / self.layout_scale) as f32
        } else {
            1.0
        };
        let map = |values: [i32; 4]| values.map(|value| value as f32 * ratio);
        EffectFrame {
            rect,
            radius: map(self.radius),
            border: map(self.border),
            clip: self.clip.map(|(rect, radius)| EffectFrameClip {
                rect: map(rect),
                radius: map(radius),
            }),
            scale: texture_scale as f32,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CachedBackdropTexture {
    pub signature: u64,
    pub texture: GlesTexture,
    pub id: Id,
    pub commit_counter: CommitCounter,
    pub sub_elements: HashMap<String, CachedBackdropSubElement>,
    /// Set by window backdrops, which keep their capture between frames.
    pub region: Option<CapturedBackdropRegion>,
}

/// A window backdrop's capture: the region it covers and the snapshots it
/// was drawn into, drawn into again while the region keeps its size.
#[derive(Debug, Clone)]
pub struct CapturedBackdropRegion {
    pub rect: Rectangle<i32, Logical>,
    pub backdrop: Option<crate::backend::snapshot::LiveWindowSnapshot>,
    pub xray: Option<crate::backend::snapshot::LiveWindowSnapshot>,
}

#[derive(Debug, Clone)]
pub struct CachedBackdropSubElement {
    pub id: Id,
    pub commit_counter: CommitCounter,
}

#[derive(Debug, Clone)]
pub struct WindowEffectElementState {
    pub signature: u64,
    pub id: Id,
    pub commit_counter: CommitCounter,
}

impl Default for WindowEffectElementState {
    fn default() -> Self {
        Self {
            signature: 0,
            id: Id::new(),
            commit_counter: CommitCounter::default(),
        }
    }
}

impl Default for CachedBackdropSubElement {
    fn default() -> Self {
        Self {
            id: Id::new(),
            commit_counter: CommitCounter::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShaderEffectSpec {
    pub rect: Rectangle<i32, Logical>,
    pub geometry: Rectangle<i32, Physical>,
    pub framebuffer_regions: Vec<BackdropFramebufferRegion>,
    pub framebuffer_capture_padding: i32,
    pub shader: CompiledEffect,
    pub alpha_bits: u32,
    pub render_scale: f32,
    pub clip_rect: Option<SnappedLogicalRect>,
    pub clip_radius: f32,
    /// What the effect belongs to (radius, border, clip, scale), for
    /// `EffectContext`. Its rect is relative to the working texture, or for a
    /// framebuffer backdrop to the content inside its capture padding.
    pub frame: EffectFrame,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackdropFramebufferRegion {
    pub area: Rectangle<i32, Logical>,
    pub geometry: Rectangle<i32, Physical>,
}

#[derive(Debug, Clone)]
pub struct ShaderEffectElementState {
    id: Id,
    commit_counter: CommitCounter,
    last_spec: Option<ShaderEffectSpec>,
    backdrop_pipeline: Arc<Mutex<EffectInstancePipelineCache>>,
    /// The last `layerSource()` capture, by its content signature.
    layer_source: Option<(u64, GlesTexture)>,
}

impl ShaderEffectElementState {
    /// Frees what a framebuffer backdrop keeps between frames: its blur
    /// targets and its `layerSource()` capture. The next draw makes them again.
    pub fn release_backdrop_pipeline(&mut self) {
        self.backdrop_pipeline = Arc::default();
        self.layer_source = None;
        self.commit_counter.increment();
    }

    pub fn backdrop_pipeline_bytes(&self) -> u64 {
        let pipeline = self
            .backdrop_pipeline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pipelines
            .iter()
            .map(|(_, pipeline)| pipeline.estimated_bytes())
            .sum::<u64>();
        pipeline
            + self
                .layer_source
                .as_ref()
                .map_or(0, |(_, texture)| texture_bytes(texture))
    }
}

impl Default for ShaderEffectElementState {
    fn default() -> Self {
        Self {
            id: Id::new(),
            commit_counter: CommitCounter::default(),
            last_spec: None,
            backdrop_pipeline: Arc::new(Mutex::new(EffectInstancePipelineCache::default())),
            layer_source: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StableShaderEffectElement {
    shader: GlesPixelProgram,
    id: Id,
    commit_counter: CommitCounter,
    area: Rectangle<i32, Logical>,
    geometry: Rectangle<i32, Physical>,
    alpha: f32,
    additional_uniforms: Vec<Uniform<'static>>,
    kind: Kind,
}

#[derive(Debug, Clone)]
pub struct StableBackdropFramebufferElement {
    shader: CompiledEffect,
    program: GlesTexProgram,
    /// `program` with the blur's last upsample in it, for a result that left it out.
    upsample_program: GlesTexProgram,
    id: Id,
    commit_counter: CommitCounter,
    area: Rectangle<i32, Logical>,
    geometry: Rectangle<i32, Physical>,
    framebuffer_regions: Vec<BackdropFramebufferRegion>,
    framebuffer_capture_padding: i32,
    alpha: f32,
    render_scale: f32,
    clip_rect: Option<SnappedLogicalRect>,
    clip_radius: f32,
    popup_source: Option<GlesTexture>,
    /// `layerSource()` and its content signature, for `renderToIfDirty()`.
    layer_source: Option<(GlesTexture, u64)>,
    pipeline: Arc<Mutex<EffectInstancePipelineCache>>,
    frame: EffectFrame,
    kind: Kind,
}

#[derive(Debug, Clone)]
pub struct StableBackdropTextureElement {
    texture: GlesTexture,
    program: GlesTexProgram,
    id: Id,
    commit_counter: CommitCounter,
    area: Rectangle<i32, Logical>,
    geometry: Rectangle<i32, Physical>,
    src: Rectangle<f64, Buffer>,
    alpha: f32,
    render_scale: f32,
    clip_rect: Option<SnappedLogicalRect>,
    clip_radius: f32,
    uv_offset: [f32; 2],
    uv_scale: [f32; 2],
    debug_label: String,
    kind: Kind,
}

thread_local! {
    /// Shared FBO reused across every off-screen blur / blend draw on this
    /// thread. Allocated lazily on first use, never freed — the FBO ID is
    /// just an integer handle (no GPU memory of its own; the attached
    /// texture is what holds the pixels), so leaking it for the program's
    /// lifetime is essentially free.
    ///
    /// Background: every `blur_texture_pass` / `blend_textures` call used
    /// to do `glGenFramebuffers` + `glDeleteFramebuffers` per draw. With
    /// dual-Kawase blur at `passes: 2` that is 4 GL FBO lifecycle pairs
    /// per backdrop element, and N backdrops × ≥60 fps multiplies that
    /// pressure. On the NVIDIA proprietary driver each pair triggers a
    /// driver-side flush + bookkeeping update — perf logs showed it as
    /// part of the dominant `libnvidia-eglcore` busy-wait. A single
    /// reusable scratch FBO with `glFramebufferTexture2D` re-attachment
    /// avoids the churn entirely.
    ///
    /// GL contexts on different GPUs share no names, so there is one FBO and one timing query
    /// pool per context, keyed by the EGL context current at the call.
    static BLUR_SCRATCH_FBO: RefCell<HashMap<usize, u32>> = RefCell::new(HashMap::new());
    /// The read side of a blit between two textures, beside `BLUR_SCRATCH_FBO` as its draw side.
    static SCRATCH_READ_FBO: RefCell<HashMap<usize, u32>> = RefCell::new(HashMap::new());
    static GPU_TIMING_STATE: RefCell<HashMap<usize, GpuTimingState>> =
        RefCell::new(HashMap::new());
    static SHARED_EFFECT_PIPELINE_CACHES: RefCell<SharedEffectPipelineCaches> =
        RefCell::new(SharedEffectPipelineCaches::default());
}

const GPU_TIMING_QUERY_COUNT: usize = 2048;
const GPU_TIMING_REPORT_INTERVAL: Duration = Duration::from_secs(1);
const SHARED_EFFECT_PIPELINE_CACHE_LIMIT: usize = 128;

/// Drops the shared effect pipeline stored under `key`, with every target,
/// blur level and state texture it holds.
pub fn purge_shared_effect_pipeline(key: &str) -> bool {
    SHARED_EFFECT_PIPELINE_CACHES.with(|caches| caches.borrow_mut().entries.remove(key).is_some())
}

/// Estimated bytes the shared effect pipeline under `key` holds.
pub fn shared_effect_pipeline_bytes(key: &str) -> Option<u64> {
    SHARED_EFFECT_PIPELINE_CACHES.with(|caches| {
        caches
            .borrow()
            .entries
            .get(key)
            .map(|entry| entry.pipeline.estimated_bytes())
    })
}

pub fn texture_bytes(texture: &GlesTexture) -> u64 {
    let size = texture.size();
    crate::backend::gpu_memory::texture_bytes(size.w, size.h, texture.format())
}

pub fn purge_shared_effect_pipeline_caches_for_window(window_id: &str) {
    SHARED_EFFECT_PIPELINE_CACHES.with(|caches| {
        let removed = caches.borrow_mut().purge_window(window_id);
        if removed > 0 {
            info!(
                window_id,
                removed, "purged closed window shader pipeline caches"
            );
        }
    });
}

/// The part of a layer backdrop key that names one layer on one output: every
/// variant of that layer shares it, whatever its size, stack position or kind.
///
/// Keys are `__layer_background_effect_{output}_{layer_id}_{index|top}_{w}x{h}`.
/// Neither the position nor the size contains `_`, so they are the last two
/// `_`-separated segments; output names and layer runtime ids contain none
/// either, so what remains names exactly one layer on one output.
fn layer_backdrop_variant_prefix(key: &str) -> Option<&str> {
    let (without_size, _) = key.rsplit_once('_')?;
    let (layer, _) = without_size.rsplit_once('_')?;
    Some(&key[..layer.len() + 1])
}

/// Shared effect pipeline keys that belong to a layer rather than a window. Every
/// `layer-top:` and `layer-lower:` key, on both backends, embeds the layer's
/// backdrop key; winit's layer-effect slots embed the layer id between colons.
/// tty's layer effect slots go through `tty:window-effect:` and are matched by
/// placement in [`is_layer_pipeline_key`].
const LAYER_PIPELINE_KEY_PREFIXES: [&str; 5] = [
    "tty:layer-top:",
    "tty:layer-lower:",
    "winit:layer-top:",
    "winit:layer-lower:",
    "winit:layer-effect:",
];

fn is_layer_pipeline_key(key: &str) -> bool {
    LAYER_PIPELINE_KEY_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix))
        || window_effect_slot_placement(key)
            .is_some_and(|placement| placement.starts_with("layer-"))
}

/// Shared pipeline keys of popup effect slots: tty renders them through the window
/// effect path (`tty:window-effect:{output}:{popup_id}:popup-*`), winit under its
/// own prefix.
fn is_popup_pipeline_key(key: &str) -> bool {
    key.starts_with("winit:popup-effect:")
        || window_effect_slot_placement(key)
            .is_some_and(|placement| placement.starts_with("popup-"))
}

/// The placement of a `tty:window-effect:{output}:{id}:{placement}` key. Windows,
/// layers and popups all render slots through that path; the placement names say
/// which (`layer-behind`, `popup-in-front`, ...). Layer and popup ids contain `:`
/// (`{client}:{protocol_id}`), so the placement is whatever follows the last one.
fn window_effect_slot_placement(key: &str) -> Option<&str> {
    key.strip_prefix("tty:window-effect:")?
        .rsplit_once(':')
        .map(|(_, placement)| placement)
}

/// Of a layer's other cached variants, the one to keep: the most recently used.
/// One spare variant absorbs a layer that flips between two shapes (an overlay
/// raised above windows and lowered to the background again, or a panel whose
/// width alternates) without reallocating a full pipeline on every flip.
fn most_recent_variant<'a>(variants: impl Iterator<Item = (&'a str, u64)>) -> Option<&'a str> {
    variants
        .max_by_key(|(_, last_used)| *last_used)
        .map(|(key, _)| key)
}

/// Whether a cache key was written for `layer_id`, in either delimiter scheme.
/// Both delimiters close the id, so `:4` never matches a key for `:42`.
fn key_names_layer(key: &str, layer_id: &str) -> bool {
    key.contains(&format!("_{layer_id}_")) || key.contains(&format!(":{layer_id}:"))
}

/// Whether a shared pipeline key is another variant of the layer backdrop that
/// `current_backdrop_key` now names: same layer, same output, but an old size, an
/// old stack position, or the other layer kind (top vs lower).
fn is_stale_layer_pipeline_variant(key: &str, current_backdrop_key: &str) -> bool {
    stale_variant_backdrop_key(key, current_backdrop_key).is_some()
}

/// The backdrop key a stale variant's pipeline key was built on, if `key` is one.
fn stale_variant_backdrop_key<'a>(key: &'a str, current_backdrop_key: &str) -> Option<&'a str> {
    let variant = layer_backdrop_variant_prefix(current_backdrop_key)?;
    [
        "tty:layer-top:",
        "tty:layer-lower:",
        "winit:layer-top:",
        "winit:layer-lower:",
    ]
    .iter()
    .find_map(|prefix| key.strip_prefix(prefix))
    .filter(|rest| rest.starts_with(variant) && *rest != current_backdrop_key)
}

/// Drops the cached effect state a layer left behind for effect rects it no
/// longer has: previous sizes, previous stack positions, and the other layer kind.
/// The most recently used other variant is kept (see [`most_recent_variant`]).
///
/// Both caches have to go together. The texture in `layer_backdrop_cache` is a
/// clone of the shared pipeline's finish target (a `GlesTexture` is an `Arc`), so
/// dropping only the alias frees nothing while the pipeline entry lives, and the
/// pipeline entry alone keeps its blur pyramid, shader target and finish target.
/// Left in the pipeline cache, every size a layer has had (a panel whose width
/// tracks window titles) and every stack position it has held (a client that
/// recreates its surfaces maps the new background in front of the old one) would
/// keep about 3.3x the effect rect in GPU memory until 128 newer keys pushed it
/// out.
pub fn evict_stale_backdrop_variants(
    cache: &mut HashMap<String, CachedBackdropTexture>,
    current_key: &str,
) {
    let Some(variant) = layer_backdrop_variant_prefix(current_key) else {
        return;
    };
    let (pipelines_removed, kept) = SHARED_EFFECT_PIPELINE_CACHES
        .with(|caches| caches.borrow_mut().evict_stale_layer_variants(current_key));
    let before = cache.len();
    // An alias is only valid while its own pipeline lives: it is that pipeline's
    // finish target.
    cache.retain(|key, _| {
        key.as_str() == current_key
            || kept.as_deref() == Some(key.as_str())
            || !key.starts_with(variant)
    });
    let removed = before - cache.len();
    if removed > 0 || pipelines_removed > 0 {
        info!(
            current_key,
            removed, pipelines_removed, "evicted stale layer backdrop variants"
        );
    }
}

/// Drops a destroyed layer's `layer_backdrop_cache` entries and every shared
/// effect pipeline keyed to it (backdrop and effect-slot pipelines), on every
/// output (see [`evict_stale_backdrop_variants`] for why both caches). Its
/// `layer_framebuffer_effect_states` entries are dropped by the caller, and its
/// `layer_effect_cache` entries by the live-layer sweep.
pub fn purge_backdrop_cache_for_layer(
    cache: &mut HashMap<String, CachedBackdropTexture>,
    layer_id: &str,
) {
    let before = cache.len();
    cache.retain(|key, _| !key_names_layer(key, layer_id));
    let removed = before - cache.len();
    let pipelines_removed =
        SHARED_EFFECT_PIPELINE_CACHES.with(|caches| caches.borrow_mut().purge_layer(layer_id));
    if removed > 0 || pipelines_removed > 0 {
        info!(
            layer_id,
            removed, pipelines_removed, "purged destroyed layer backdrop textures"
        );
    }
}

/// Drops shared effect pipelines of popups that no longer exist. Popup effect
/// slots are keyed by popup id and nothing else removes them, so every menu
/// opened under a new protocol id would keep its blur pipeline until the
/// 128-entry cap pushed it out.
pub fn retain_shared_effect_pipeline_caches_for_live_popups(
    live_ids: &std::collections::HashSet<String>,
) {
    let removed = SHARED_EFFECT_PIPELINE_CACHES
        .with(|caches| caches.borrow_mut().retain_live_popups(live_ids));
    if removed > 0 {
        info!(removed, "swept popup effect pipelines for closed popups");
    }
}

/// Drops `layer_backdrop_cache` entries and shared effect pipelines whose layer
/// is no longer live.
///
/// [`purge_backdrop_cache_for_layer`] is driven by `layer_destroyed` and output
/// removal, neither of which fires for every departure — on an abrupt client
/// exit `wl_surface().client()` is already `None`, so `layer_runtime_id` degrades
/// to `unknown-client:<id>` and cannot match the keys written while the client
/// was alive. Sweeping against the live set needs no event to fire, so it also
/// covers a close the compositor missed. Mirrors
/// `retain_effect_texture_cache_for_live_ids`, which cannot be reused here: it
/// tests `{id}@` as a key *prefix*, while these keys carry the id between
/// delimiters after the output name.
pub fn retain_backdrop_cache_for_live_layers(
    cache: &mut HashMap<String, CachedBackdropTexture>,
    live_ids: &std::collections::HashSet<String>,
) {
    let before = cache.len();
    if !cache.is_empty() {
        let needles = live_ids
            .iter()
            .map(|id| format!("_{id}_"))
            .collect::<Vec<_>>();
        cache.retain(|key, _| needles.iter().any(|needle| key.contains(needle.as_str())));
    }
    let removed = before - cache.len();
    let pipelines_removed = SHARED_EFFECT_PIPELINE_CACHES
        .with(|caches| caches.borrow_mut().retain_live_layers(live_ids));
    if removed > 0 || pipelines_removed > 0 {
        info!(
            removed,
            pipelines_removed, "swept layer backdrop textures for departed layers"
        );
    }
}

#[derive(Debug, Default)]
struct SnapshotFallbackAggregate {
    samples: u64,
    total_scene_elements: u64,
    total_pixels: u64,
}

#[derive(Debug)]
struct SnapshotFallbackDebugState {
    aggregates: HashMap<&'static str, SnapshotFallbackAggregate>,
    last_report: Instant,
}

impl Default for SnapshotFallbackDebugState {
    fn default() -> Self {
        Self {
            aggregates: HashMap::new(),
            last_report: Instant::now(),
        }
    }
}

fn snapshot_fallback_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        gpu_timing_debug_enabled()
            || std::env::var_os("SHOJI_SNAPSHOT_FALLBACK_DEBUG")
                .is_some_and(|value| value != "0" && !value.is_empty())
    })
}

pub(crate) fn record_snapshot_fallback(
    source: &'static str,
    size: (i32, i32),
    scene_elements: usize,
) {
    if !snapshot_fallback_debug_enabled() {
        return;
    }

    static STATE: OnceLock<Mutex<SnapshotFallbackDebugState>> = OnceLock::new();
    let state = STATE.get_or_init(|| Mutex::new(SnapshotFallbackDebugState::default()));
    let Ok(mut state) = state.lock() else {
        return;
    };

    let pixels = size.0.max(0) as u64 * size.1.max(0) as u64;
    let aggregate = state.aggregates.entry(source).or_default();
    aggregate.samples += 1;
    aggregate.total_scene_elements = aggregate
        .total_scene_elements
        .saturating_add(scene_elements as u64);
    aggregate.total_pixels = aggregate.total_pixels.saturating_add(pixels);

    if state.last_report.elapsed() < GPU_TIMING_REPORT_INTERVAL {
        return;
    }
    state.last_report = Instant::now();

    for (source, aggregate) in state.aggregates.drain() {
        info!(
            source,
            samples = aggregate.samples,
            average_scene_elements =
                aggregate.total_scene_elements as f64 / aggregate.samples.max(1) as f64,
            average_megapixels =
                aggregate.total_pixels as f64 / aggregate.samples.max(1) as f64 / 1_000_000.0,
            "snapshot fallback aggregate"
        );
    }
}

#[derive(Debug)]
struct PendingGpuTiming {
    label: &'static str,
    start_query: u32,
    end_query: u32,
    pixels: u64,
}

#[derive(Debug, Default)]
struct GpuTimingAggregate {
    samples: u64,
    total_ns: u64,
    max_ns: u64,
    total_pixels: u64,
}

#[derive(Debug)]
struct GpuTimingState {
    initialized: bool,
    supported: bool,
    free_queries: Vec<u32>,
    pending: VecDeque<PendingGpuTiming>,
    aggregates: HashMap<&'static str, GpuTimingAggregate>,
    last_report: Instant,
}

impl Default for GpuTimingState {
    fn default() -> Self {
        Self {
            initialized: false,
            supported: false,
            free_queries: Vec::new(),
            pending: VecDeque::new(),
            aggregates: HashMap::new(),
            last_report: Instant::now(),
        }
    }
}

impl GpuTimingState {
    fn ensure_initialized(&mut self, gl: &ffi::Gles2) {
        if self.initialized {
            return;
        }
        self.initialized = true;

        let extensions = unsafe {
            let ptr = gl.GetString(ffi::EXTENSIONS);
            (!ptr.is_null()).then(|| CStr::from_ptr(ptr.cast()).to_string_lossy())
        };
        self.supported = extensions.as_deref().is_some_and(|extensions| {
            extensions
                .split_ascii_whitespace()
                .any(|extension| extension == "GL_EXT_disjoint_timer_query")
        });
        if !self.supported {
            warn!("GPU timing debug requested but GL_EXT_disjoint_timer_query is unavailable");
            return;
        }

        self.free_queries.resize(GPU_TIMING_QUERY_COUNT, 0);
        unsafe {
            gl.GenQueriesEXT(
                self.free_queries.len() as ffi::types::GLsizei,
                self.free_queries.as_mut_ptr(),
            );
        }
        info!(
            query_count = self.free_queries.len(),
            "GPU timing debug initialized"
        );
    }

    fn collect(&mut self, gl: &ffi::Gles2) {
        while let Some(front) = self.pending.front() {
            let mut available = 0;
            unsafe {
                gl.GetQueryObjectuivEXT(
                    front.end_query,
                    ffi::QUERY_RESULT_AVAILABLE,
                    &mut available,
                );
            }
            if available == 0 {
                break;
            }

            let pending = self.pending.pop_front().expect("front should exist");
            let mut start_ns = 0;
            let mut end_ns = 0;
            unsafe {
                gl.GetQueryObjecti64vEXT(pending.start_query, ffi::QUERY_RESULT, &mut start_ns);
                gl.GetQueryObjecti64vEXT(pending.end_query, ffi::QUERY_RESULT, &mut end_ns);
            }
            self.free_queries.push(pending.start_query);
            self.free_queries.push(pending.end_query);

            let elapsed_ns = end_ns.saturating_sub(start_ns) as u64;
            let aggregate = self.aggregates.entry(pending.label).or_default();
            aggregate.samples += 1;
            aggregate.total_ns = aggregate.total_ns.saturating_add(elapsed_ns);
            aggregate.max_ns = aggregate.max_ns.max(elapsed_ns);
            aggregate.total_pixels = aggregate.total_pixels.saturating_add(pending.pixels);
        }

        if self.last_report.elapsed() < GPU_TIMING_REPORT_INTERVAL || self.aggregates.is_empty() {
            return;
        }
        self.last_report = Instant::now();

        for (label, aggregate) in self.aggregates.drain() {
            info!(
                label,
                samples = aggregate.samples,
                total_gpu_ms = aggregate.total_ns as f64 / 1_000_000.0,
                average_gpu_ms =
                    aggregate.total_ns as f64 / aggregate.samples.max(1) as f64 / 1_000_000.0,
                max_gpu_ms = aggregate.max_ns as f64 / 1_000_000.0,
                average_megapixels =
                    aggregate.total_pixels as f64 / aggregate.samples.max(1) as f64 / 1_000_000.0,
                pending_spans = self.pending.len(),
                "GPU timing aggregate"
            );
        }
    }

    fn begin(
        &mut self,
        gl: &ffi::Gles2,
        label: &'static str,
        size: (i32, i32),
    ) -> Option<PendingGpuTiming> {
        self.ensure_initialized(gl);
        if !self.supported {
            return None;
        }
        self.collect(gl);

        if self.free_queries.len() < 2 {
            return None;
        }
        let end_query = self
            .free_queries
            .pop()
            .expect("query pool should have two entries");
        let start_query = self.free_queries.pop()?;
        unsafe {
            gl.QueryCounterEXT(start_query, ffi::TIMESTAMP_EXT);
        }
        Some(PendingGpuTiming {
            label,
            start_query,
            end_query,
            pixels: size.0.max(0) as u64 * size.1.max(0) as u64,
        })
    }

    fn end(&mut self, gl: &ffi::Gles2, pending: PendingGpuTiming) {
        unsafe {
            gl.QueryCounterEXT(pending.end_query, ffi::TIMESTAMP_EXT);
        }
        self.pending.push_back(pending);
    }
}

pub(crate) fn gpu_timing_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("SHOJI_GPU_TIMING_DEBUG")
            .is_some_and(|value| value != "0" && !value.is_empty())
    })
}

pub(crate) fn gpu_element_timing_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        gpu_timing_debug_enabled()
            && std::env::var_os("SHOJI_GPU_ELEMENT_TIMING_DEBUG")
                .is_some_and(|value| value != "0" && !value.is_empty())
    })
}

pub(crate) struct GpuTimingFrameSpan(PendingGpuTiming);

pub(crate) fn begin_gpu_timing_frame_span(
    frame: &mut GlesFrame<'_, '_>,
    label: &'static str,
    size: (i32, i32),
) -> Option<GpuTimingFrameSpan> {
    if !gpu_timing_debug_enabled() {
        return None;
    }

    frame
        .with_context(|gl| with_gpu_timing_state(|state| state.begin(gl, label, size)))
        .ok()
        .flatten()
        .map(GpuTimingFrameSpan)
}

pub(crate) fn end_gpu_timing_frame_span(
    frame: &mut GlesFrame<'_, '_>,
    span: Option<GpuTimingFrameSpan>,
) {
    let Some(GpuTimingFrameSpan(pending)) = span else {
        return;
    };
    let _ = frame.with_context(|gl| {
        with_gpu_timing_state(|state| state.end(gl, pending));
    });
}

pub(crate) fn with_gpu_timing_gl_span<R>(
    gl: &ffi::Gles2,
    label: &'static str,
    size: (i32, i32),
    func: impl FnOnce() -> R,
) -> R {
    if !gpu_timing_debug_enabled() {
        return func();
    }

    let pending = with_gpu_timing_state(|state| state.begin(gl, label, size));
    let result = func();
    if let Some(pending) = pending {
        with_gpu_timing_state(|state| state.end(gl, pending));
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Cached captures may include a blur halo and need a cropped opaque texture for reuse. Direct
// framebuffer captures already match the displayed rectangle, so the final display draw can force
// opacity without materializing another full-area texture.
enum BackdropFinishMode {
    Materialize,
    DeferToDisplay,
}

pub(crate) fn with_gpu_timing_renderer_span<R>(
    renderer: &mut GlesRenderer,
    label: &'static str,
    size: (i32, i32),
    func: impl FnOnce(&mut GlesRenderer) -> R,
) -> R {
    if !gpu_timing_debug_enabled() {
        return func(renderer);
    }

    let pending = renderer
        .with_context(|gl| with_gpu_timing_state(|state| state.begin(gl, label, size)))
        .ok()
        .flatten();
    let result = func(renderer);
    if let Some(pending) = pending {
        let _ = renderer.with_context(|gl| {
            with_gpu_timing_state(|state| state.end(gl, pending));
        });
    }
    result
}

pub fn framebuffer_backdrop_element_for_output_rect(
    renderer: &mut GlesRenderer,
    state: &mut ShaderEffectElementState,
    rect: LogicalRect,
    effect: CompiledEffect,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Result<StableBackdropFramebufferElement, ShaderEffectError> {
    framebuffer_backdrop_element_for_output_rects(
        renderer,
        state,
        &[rect],
        effect,
        output_geo,
        scale,
        alpha,
    )?
    .ok_or(ShaderEffectError::Gles(GlesError::FramebufferBindingError))
}

pub fn framebuffer_backdrop_element_for_output_rects(
    renderer: &mut GlesRenderer,
    state: &mut ShaderEffectElementState,
    rects: &[LogicalRect],
    effect: CompiledEffect,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Result<Option<StableBackdropFramebufferElement>, ShaderEffectError> {
    framebuffer_backdrop_element_for_output_rects_with_popup_source(
        renderer, state, rects, effect, output_geo, scale, alpha, None,
    )
}

/// A layer `behind` effect resolved from the framebuffer, with the layer's
/// own capture (see [`ShaderEffectElementState::set_layer_source`]) as
/// `layerSource()`.
pub fn framebuffer_backdrop_element_for_layer(
    renderer: &mut GlesRenderer,
    state: &mut ShaderEffectElementState,
    rects: &[LogicalRect],
    effect: CompiledEffect,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Result<Option<StableBackdropFramebufferElement>, ShaderEffectError> {
    // A layer whose effect changed (a blur region set after the first
    // commit, or a new surface given a destroyed one's runtime id) must not
    // run its new pipeline over the old effect's capture.
    if !effect.uses_layer_source_input() {
        state.layer_source = None;
    }
    let layer_source = state
        .layer_source
        .as_ref()
        .map(|(signature, texture)| (texture.clone(), *signature));
    let element = framebuffer_backdrop_element_for_output_rects_with_popup_source(
        renderer,
        state,
        rects,
        effect,
        output_geo,
        scale,
        alpha,
        None,
    )?;
    Ok(element.map(|mut element| {
        element.layer_source = layer_source;
        element
    }))
}

pub fn framebuffer_backdrop_element_for_output_rects_with_popup_source(
    renderer: &mut GlesRenderer,
    state: &mut ShaderEffectElementState,
    rects: &[LogicalRect],
    effect: CompiledEffect,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
    popup_source: Option<GlesTexture>,
) -> Result<Option<StableBackdropFramebufferElement>, ShaderEffectError> {
    framebuffer_backdrop_element(
        renderer,
        state,
        rects,
        effect,
        output_geo,
        scale,
        alpha,
        popup_source,
        EffectFrame::plain(None, scale.x),
    )
}

/// A window slot effect over `rect` whose `backdropSource()` is the
/// framebuffer under the slot, not the window. `frame` is the window within
/// the working texture, as for the slot's captured inputs.
pub fn framebuffer_backdrop_element_for_window_effect(
    renderer: &mut GlesRenderer,
    state: &mut ShaderEffectElementState,
    rect: LogicalRect,
    frame: EffectFrame,
    effect: CompiledEffect,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Result<Option<StableBackdropFramebufferElement>, ShaderEffectError> {
    framebuffer_backdrop_element(
        renderer,
        state,
        &[rect],
        effect,
        output_geo,
        scale,
        alpha,
        None,
        frame,
    )
}

#[allow(clippy::too_many_arguments)]
fn framebuffer_backdrop_element(
    renderer: &mut GlesRenderer,
    state: &mut ShaderEffectElementState,
    rects: &[LogicalRect],
    effect: CompiledEffect,
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
    popup_source: Option<GlesTexture>,
    frame: EffectFrame,
) -> Result<Option<StableBackdropFramebufferElement>, ShaderEffectError> {
    let Some(rect) = crate::backend::window::bounding_box_for_rects(rects) else {
        return Ok(None);
    };
    let area = LogicalRect::new(
        rect.x - output_geo.loc.x,
        rect.y - output_geo.loc.y,
        rect.width,
        rect.height,
    );
    let geometry =
        crate::backend::visual::logical_rect_to_physical_rect(rect, output_geo.loc, scale);
    let framebuffer_capture_padding = framebuffer_capture_padding(&effect, scale.x as f32);
    let framebuffer_regions = if rects.len() == 1 && rects[0] == rect {
        Vec::new()
    } else {
        rects
            .iter()
            .copied()
            .map(|region| {
                let region_area = Rectangle::new(
                    Point::from((region.x - rect.x, region.y - rect.y)),
                    (region.width, region.height).into(),
                );
                let mut region_geometry = crate::backend::visual::logical_rect_to_physical_rect(
                    region,
                    output_geo.loc,
                    scale,
                );
                region_geometry.loc -= geometry.loc;
                BackdropFramebufferRegion {
                    area: region_area,
                    geometry: region_geometry,
                }
            })
            .collect()
    };
    let mut element = state.backdrop_element(
        renderer,
        ShaderEffectSpec {
            rect: Rectangle::new(
                Point::from((area.x, area.y)),
                (area.width, area.height).into(),
            ),
            geometry,
            framebuffer_regions,
            framebuffer_capture_padding,
            shader: effect,
            alpha_bits: alpha.to_bits(),
            render_scale: scale.x as f32,
            clip_rect: None,
            clip_radius: 0.0,
            frame,
        },
    )?;
    element.popup_source = popup_source;
    Ok(Some(element))
}

/// Ensures a thread-local scratch FBO exists and returns its id. Must be
/// called from inside a GL context (`with_context`). Re-binding the FBO and
/// re-attaching textures is the caller's responsibility.
///
/// # Safety
/// The caller guarantees they hold a current GL context for the calling
/// thread.
#[inline]
pub(crate) unsafe fn ensure_blur_scratch_fbo(gl: &smithay::backend::renderer::gles::ffi::Gles2) -> u32 {
    let context = current_egl_context();
    BLUR_SCRATCH_FBO.with(|fbos| {
        *fbos.borrow_mut().entry(context).or_insert_with(|| {
            let mut fbo = 0;
            unsafe { gl.GenFramebuffers(1, &mut fbo as *mut _) };
            fbo
        })
    })
}

/// [`ensure_blur_scratch_fbo`]'s twin for the source of a blit.
///
/// # Safety
/// The caller guarantees they hold a current GL context for the calling
/// thread.
unsafe fn ensure_scratch_read_fbo(gl: &smithay::backend::renderer::gles::ffi::Gles2) -> u32 {
    let context = current_egl_context();
    SCRATCH_READ_FBO.with(|fbos| {
        *fbos.borrow_mut().entry(context).or_insert_with(|| {
            let mut fbo = 0;
            unsafe { gl.GenFramebuffers(1, &mut fbo as *mut _) };
            fbo
        })
    })
}

/// Fills the part of `texture` outside `captured` with the pixels on `captured`'s edges, the way
/// sampling a texture of `captured`'s size clamps to its edge.
///
/// # Safety
/// The caller holds a current GL context, with the blur scratch FBO free to rebind; it leaves
/// that FBO bound as the draw framebuffer and the read framebuffer for the caller to restore.
unsafe fn extend_edges_past(
    gl: &ffi::Gles2,
    texture: u32,
    size: Size<i32, Buffer>,
    captured: Rectangle<i32, Buffer>,
) {
    let (x0, y0) = (captured.loc.x, captured.loc.y);
    let (x1, y1) = (x0 + captured.size.w, y0 + captured.size.h);
    unsafe {
        gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, ensure_blur_scratch_fbo(gl));
        gl.FramebufferTexture2D(
            ffi::DRAW_FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            texture,
            0,
        );
        gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, ensure_scratch_read_fbo(gl));
        gl.FramebufferTexture2D(
            ffi::READ_FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            texture,
            0,
        );
        // Columns first over the captured rows, then whole rows, so the corners take the
        // corner pixels. Source and destination never overlap, which a blit within one
        // texture needs.
        let strips = [
            (x0 > 0).then_some(([x0, y0, x0 + 1, y1], [0, y0, x0, y1])),
            (x1 < size.w).then_some(([x1 - 1, y0, x1, y1], [x1, y0, size.w, y1])),
            (y0 > 0).then_some(([0, y0, size.w, y0 + 1], [0, 0, size.w, y0])),
            (y1 < size.h).then_some(([0, y1 - 1, size.w, y1], [0, y1, size.w, size.h])),
        ];
        for (src, dst) in strips.into_iter().flatten() {
            gl.BlitFramebuffer(
                src[0],
                src[1],
                src[2],
                src[3],
                dst[0],
                dst[1],
                dst[2],
                dst[3],
                ffi::COLOR_BUFFER_BIT,
                ffi::NEAREST,
            );
        }
    }
}

fn ensure_backdrop_capture_textures(
    renderer: &mut GlesRenderer,
    inner: &mut BackdropFramebufferCache,
    size: Size<i32, Buffer>,
    scratch_size: Option<Size<i32, Buffer>>,
) -> Result<(), GlesError> {
    if inner
        .framebuffer
        .as_ref()
        .is_none_or(|fb| fb.size() != size)
    {
        inner.framebuffer = Some(renderer.create_buffer(Fourcc::Abgr8888, size)?);
    }
    match scratch_size {
        None => inner.transformed_scratch = None,
        Some(scratch_size) => {
            if inner
                .transformed_scratch
                .as_ref()
                .is_none_or(|tex| tex.size() != scratch_size)
            {
                inner.transformed_scratch =
                    Some(renderer.create_buffer(Fourcc::Abgr8888, scratch_size)?);
            }
        }
    }
    Ok(())
}

fn current_egl_context() -> usize {
    unsafe { smithay::backend::egl::ffi::egl::GetCurrentContext() as usize }
}

/// Drops the per-context GL names of a renderer that is going away, before a new context can
/// be created at the same address. Their objects go with the context.
pub(crate) fn forget_renderer_gl_names(renderer: &GlesRenderer) {
    let context = renderer.egl_context().get_context_handle() as usize;
    BLUR_SCRATCH_FBO.with(|fbos| fbos.borrow_mut().remove(&context));
    GPU_TIMING_STATE.with(|states| states.borrow_mut().remove(&context));
}

fn with_gpu_timing_state<R>(func: impl FnOnce(&mut GpuTimingState) -> R) -> R {
    let context = current_egl_context();
    GPU_TIMING_STATE.with(|states| func(states.borrow_mut().entry(context).or_default()))
}

#[derive(Debug, Default)]
struct BackdropFramebufferCache {
    framebuffer: Option<GlesTexture>,
    /// Blit staging for transformed outputs: holds the raw framebuffer-space
    /// pixels (rotated/flipped orientation) before they are rendered back into
    /// `framebuffer` in untransformed element orientation.
    transformed_scratch: Option<GlesTexture>,
    rendered: Option<GlesTexture>,
    /// `sample_src` is in the coordinates of the capture, which `rendered` is not when this is
    /// set.
    sample_src: Option<Rectangle<f64, Buffer>>,
    upsample: Option<DeferredUpsample>,
}

/// Per-element render targets for a compiled effect pipeline. Slots are
/// consumed in execution order and reused on subsequent frames. This keeps
/// the cache independent of JSX shape while avoiding per-frame texture
/// allocation for shader, blend, crop, finish, and blur stages.
#[derive(Debug, Default)]
struct EffectPipelineCache {
    targets: Vec<EffectPipelineTarget>,
    /// Incremented by `begin_frame`; a target is in use for the current pipeline run when its
    /// `last_used_run` equals this.
    run: u64,
    blur_pyramids: Vec<Vec<Option<GlesTexture>>>,
    next_blur_pyramid: usize,
    states: HashMap<String, EffectStateSlot>,
    target_format: Option<Fourcc>,
}

/// One pipeline per GL context: a window on outputs of two GPUs runs its effect on both.
#[derive(Debug, Default)]
pub(crate) struct EffectInstancePipelineCache {
    pipelines: Vec<(ContextId<GlesTexture>, EffectPipelineCache)>,
    /// The output's last framebuffer backdrop result, for a capture rendered
    /// after it in the same frame (screencopy, image copy). Those render into
    /// a damage tracker of their own and would run the pipeline again, and a
    /// second run takes the pooled targets the output's result still lives in.
    last_backdrop: Option<LastBackdrop>,
}

#[derive(Debug)]
struct LastBackdrop {
    context: ContextId<GlesTexture>,
    commit: CommitCounter,
    capture_size: Size<i32, Buffer>,
    dst_size: Size<i32, Physical>,
    texture: GlesTexture,
    sample_src: Option<Rectangle<f64, Buffer>>,
    upsample: Option<DeferredUpsample>,
}

impl EffectInstancePipelineCache {
    fn begin_frame(&mut self, renderer: &GlesRenderer) -> &mut EffectPipelineCache {
        let renderer_context_id = renderer.context_id();
        let index = match self
            .pipelines
            .iter()
            .position(|(context, _)| *context == renderer_context_id)
        {
            Some(index) => index,
            None => {
                self.pipelines
                    .push((renderer_context_id, EffectPipelineCache::default()));
                self.pipelines.len() - 1
            }
        };
        let pipeline = &mut self.pipelines[index].1;
        pipeline.begin_frame();
        pipeline
    }
}

#[derive(Debug)]
struct EffectPipelineTarget {
    texture: GlesTexture,
    format: Fourcc,
    last_used_run: u64,
}

/// Pipeline runs a pooled target may sit unused before it is freed. Long enough that a
/// `renderToIfDirty()` side pipeline that re-runs every few seconds keeps its textures, short
/// enough that sizes left behind by a resize do not pile up.
const EFFECT_TARGET_IDLE_RUNS: u64 = 600;

#[derive(Debug)]
struct EffectStateSlot {
    descriptor: EffectStateTexture,
    textures: [GlesTexture; 2],
    current: usize,
    /// `renderToIfDirty()`: signature of everything the last write depended on. `None` until
    /// the first write, and again whenever the slot is reallocated (resize, format change).
    dirty_key: Option<u64>,
}

impl EffectPipelineCache {
    fn estimated_bytes(&self) -> u64 {
        let targets = self
            .targets
            .iter()
            .map(|target| texture_bytes(&target.texture));
        let pyramids = self.blur_pyramids.iter().flatten().flatten().map(texture_bytes);
        let states = self
            .states
            .values()
            .flat_map(|slot| slot.textures.iter())
            .map(texture_bytes);
        targets.chain(pyramids).chain(states).sum()
    }

    fn begin_frame(&mut self) {
        self.run = self.run.wrapping_add(1);
        let run = self.run;
        self.targets
            .retain(|target| run.wrapping_sub(target.last_used_run) <= EFFECT_TARGET_IDLE_RUNS);
        self.next_blur_pyramid = 0;
    }

    /// Hands out a scratch target for the current pipeline run. Targets are pooled by
    /// (size, format) rather than by call order: a `renderToIfDirty()` side pipeline that is
    /// skipped on some runs would otherwise shift every later stage onto a slot of the wrong
    /// size or format and force a reallocation each time it toggles.
    fn target(
        &mut self,
        renderer: &mut GlesRenderer,
        size: (i32, i32),
    ) -> Result<GlesTexture, ShaderEffectError> {
        let expected = Size::<i32, Buffer>::from(size);
        let format = self.target_format.unwrap_or(Fourcc::Abgr8888);
        let run = self.run;
        if let Some(target) = self.targets.iter_mut().find(|target| {
            target.last_used_run != run
                && target.format == format
                && target.texture.size() == expected
        }) {
            target.last_used_run = run;
            return Ok(target.texture.clone());
        }
        // A miss means this pipeline's working size changed (a window being resized or
        // animated changes it every frame). Targets of any other size that this run has not
        // touched are leftovers of the previous size: free them now, before allocating, the way
        // the old index-based pool replaced its slots in place. Keeping them around — they are
        // full-window textures — piled up hundreds of megabytes within a second of resizing
        // and stalled the GPU on memory pressure. Same-size idle targets stay: that is what a
        // skipped `renderToIfDirty()` side pipeline comes back to.
        self.targets
            .retain(|target| target.last_used_run == run || target.texture.size() == expected);
        let texture = Offscreen::<GlesTexture>::create_buffer(renderer, format, expected)?;
        self.targets.push(EffectPipelineTarget {
            texture: texture.clone(),
            format,
            last_used_run: run,
        });
        Ok(texture)
    }

    /// `renderToIfDirty()`: whether the state must be (re)written for `dirty_key`.
    fn state_is_dirty(
        &mut self,
        renderer: &mut GlesRenderer,
        descriptor: &EffectStateTexture,
        base_size: (i32, i32),
        dirty_key: u64,
    ) -> Result<bool, ShaderEffectError> {
        self.ensure_state(renderer, descriptor, base_size)?;
        Ok(self
            .states
            .get(&descriptor.name)
            .is_none_or(|slot| slot.dirty_key != Some(dirty_key)))
    }

    /// `renderToIfDirty()`: make `source` the state's current texture *without copying it*.
    /// The texture is taken out of the scratch pool so later runs cannot overwrite it, which
    /// also keeps it bit-identical to (and in the same coordinate system as) what `save()` /
    /// `get()` would have exposed inside the side pipeline. A texture that does not come from
    /// the pool (an input passed straight through) is owned elsewhere, so that case falls back
    /// to the copying commit.
    fn adopt_state(
        &mut self,
        renderer: &mut GlesRenderer,
        descriptor: &EffectStateTexture,
        base_size: (i32, i32),
        source: &GlesTexture,
        dirty_key: u64,
    ) -> Result<(), ShaderEffectError> {
        self.ensure_state(renderer, descriptor, base_size)?;
        let expected_size =
            Size::<i32, Buffer>::from(effect_state_size(base_size, descriptor.scale));
        let expected_format = effect_state_fourcc(descriptor.format);
        let pooled = self.targets.iter().position(|target| {
            target.texture.tex_id() == source.tex_id()
                && target.format == expected_format
                && target.texture.size() == expected_size
        });
        match pooled {
            Some(index) => {
                let slot = self
                    .states
                    .get_mut(&descriptor.name)
                    .expect("state was ensured");
                let next = 1 - slot.current;
                // Swap rather than drop: the state texture being replaced goes back into the
                // pool in the adopted one's place, so a side pipeline that is dirty every
                // frame (the layer is animating) settles into zero allocations per run instead
                // of creating and freeing a full-size float texture each time.
                let replaced = std::mem::replace(&mut slot.textures[next], source.clone());
                slot.current = next;
                let pooled = &mut self.targets[index];
                if replaced.size() == expected_size {
                    pooled.texture = replaced;
                    // Free for reuse from the next request on; nothing reads it any more.
                    pooled.last_used_run = self.run.wrapping_sub(1);
                } else {
                    self.targets.swap_remove(index);
                }
            }
            None => self.commit_state(renderer, descriptor, base_size, source)?,
        }
        self.states
            .get_mut(&descriptor.name)
            .expect("state was ensured")
            .dirty_key = Some(dirty_key);
        Ok(())
    }

    fn blur_pyramid(&mut self) -> &mut Vec<Option<GlesTexture>> {
        let index = self.next_blur_pyramid;
        self.next_blur_pyramid += 1;
        if index == self.blur_pyramids.len() {
            self.blur_pyramids.push(Vec::new());
        }
        &mut self.blur_pyramids[index]
    }

    fn state_texture(
        &mut self,
        renderer: &mut GlesRenderer,
        descriptor: &EffectStateTexture,
        base_size: (i32, i32),
    ) -> Result<GlesTexture, ShaderEffectError> {
        self.ensure_state(renderer, descriptor, base_size)?;
        let slot = self
            .states
            .get(&descriptor.name)
            .expect("state was ensured");
        Ok(slot.textures[slot.current].clone())
    }

    fn commit_state(
        &mut self,
        renderer: &mut GlesRenderer,
        descriptor: &EffectStateTexture,
        base_size: (i32, i32),
        source: &GlesTexture,
    ) -> Result<(), ShaderEffectError> {
        self.ensure_state(renderer, descriptor, base_size)?;
        let slot = self
            .states
            .get_mut(&descriptor.name)
            .expect("state was ensured");
        let next = 1 - slot.current;
        copy_effect_texture(renderer, source, &slot.textures[next])?;
        slot.current = next;
        Ok(())
    }

    fn ensure_state(
        &mut self,
        renderer: &mut GlesRenderer,
        descriptor: &EffectStateTexture,
        base_size: (i32, i32),
    ) -> Result<(), ShaderEffectError> {
        let size = effect_state_size(base_size, descriptor.scale);
        let needs_reallocate = self.states.get(&descriptor.name).is_none_or(|slot| {
            slot.descriptor != *descriptor
                || slot.textures[slot.current].size() != Size::<i32, Buffer>::from(size)
        });
        if !needs_reallocate {
            return Ok(());
        }

        let previous = self
            .states
            .get(&descriptor.name)
            .map(|slot| slot.textures[slot.current].clone());
        let format = effect_state_fourcc(descriptor.format);
        let textures = [
            Offscreen::<GlesTexture>::create_buffer(renderer, format, size.into())?,
            Offscreen::<GlesTexture>::create_buffer(renderer, format, size.into())?,
        ];
        clear_effect_texture(renderer, &textures[0])?;
        clear_effect_texture(renderer, &textures[1])?;
        if descriptor.resize == EffectStateResizePolicy::Stretch
            && let Some(previous) = previous
        {
            copy_effect_texture(renderer, &previous, &textures[0])?;
        }
        self.states.insert(
            descriptor.name.clone(),
            EffectStateSlot {
                descriptor: descriptor.clone(),
                textures,
                current: 0,
                dirty_key: None,
            },
        );
        Ok(())
    }
}

fn effect_state_size(base_size: (i32, i32), scale: f32) -> (i32, i32) {
    (
        ((base_size.0 as f32 * scale).round() as i32).max(1),
        ((base_size.1 as f32 * scale).round() as i32).max(1),
    )
}

fn effect_state_fourcc(format: EffectStateTextureFormat) -> Fourcc {
    match format {
        EffectStateTextureFormat::Rgba8 => Fourcc::Abgr8888,
        // Smithay currently exposes RGBA16F, but not an RG16F offscreen
        // target. Keep the RG API semantics while storing unused BA channels.
        EffectStateTextureFormat::Rg16f | EffectStateTextureFormat::Rgba16f => {
            Fourcc::Abgr16161616f
        }
    }
}

fn clear_effect_texture(
    renderer: &mut GlesRenderer,
    texture: &GlesTexture,
) -> Result<(), ShaderEffectError> {
    renderer.with_context(|gl| unsafe {
        let fbo = ensure_blur_scratch_fbo(gl);
        gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);
        gl.FramebufferTexture2D(
            ffi::DRAW_FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            texture.tex_id(),
            0,
        );
        gl.Disable(ffi::SCISSOR_TEST);
        gl.ClearColor(0.0, 0.0, 0.0, 0.0);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, 0);
        gl.Enable(ffi::SCISSOR_TEST);
        Ok::<_, GlesError>(())
    })??;
    Ok(())
}

fn copy_effect_texture(
    renderer: &mut GlesRenderer,
    source: &GlesTexture,
    target: &GlesTexture,
) -> Result<(), ShaderEffectError> {
    renderer.render_texture_to_texture(
        source,
        target,
        Rectangle::from_size(source.size().to_f64()),
        None,
        &[],
    )?;
    Ok(())
}

#[derive(Debug)]
struct SharedEffectPipelineCache {
    renderer_context_id: ContextId<GlesTexture>,
    pipeline: EffectPipelineCache,
    last_used: u64,
}

#[derive(Debug, Default)]
struct SharedEffectPipelineCaches {
    generation: u64,
    entries: HashMap<String, SharedEffectPipelineCache>,
    /// Fingerprint of the live layer set at the last sweep.
    swept_live_layers: Option<u64>,
    /// Fingerprint of the live popup set at the last sweep.
    swept_live_popups: Option<u64>,
}

/// Order-independent fingerprint of a set of surface ids.
fn live_set_fingerprint(live_ids: &std::collections::HashSet<String>) -> u64 {
    use std::hash::{Hash, Hasher};
    live_ids.iter().fold(live_ids.len() as u64, |acc, id| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        id.hash(&mut hasher);
        acc ^ hasher.finish()
    })
}

impl SharedEffectPipelineCaches {
    fn purge_layer(&mut self, layer_id: &str) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|key, _| !(is_layer_pipeline_key(key) && key_names_layer(key, layer_id)));
        before.saturating_sub(self.entries.len())
    }

    /// Evicts the other variants of the layer `current_backdrop_key` names, except
    /// the most recently used one, whose backdrop key is returned so its alias can
    /// stay too.
    fn evict_stale_layer_variants(
        &mut self,
        current_backdrop_key: &str,
    ) -> (usize, Option<String>) {
        let kept_pipeline = most_recent_variant(self.entries.iter().filter_map(|(key, entry)| {
            stale_variant_backdrop_key(key, current_backdrop_key)
                .map(|_| (key.as_str(), entry.last_used))
        }))
        .map(str::to_string);
        let before = self.entries.len();
        self.entries.retain(|key, _| {
            kept_pipeline.as_deref() == Some(key.as_str())
                || !is_stale_layer_pipeline_variant(key, current_backdrop_key)
        });
        let kept = kept_pipeline.as_deref().and_then(|key| {
            stale_variant_backdrop_key(key, current_backdrop_key).map(str::to_string)
        });
        (before.saturating_sub(self.entries.len()), kept)
    }

    /// Drops popup slot pipelines whose popup is gone; skipped while the live set
    /// is unchanged, for the same reason as [`Self::retain_live_layers`].
    fn retain_live_popups(&mut self, live_ids: &std::collections::HashSet<String>) -> usize {
        let fingerprint = live_set_fingerprint(live_ids);
        if self.swept_live_popups == Some(fingerprint) {
            return 0;
        }
        self.swept_live_popups = Some(fingerprint);
        let before = self.entries.len();
        self.entries.retain(|key, _| {
            !is_popup_pipeline_key(key)
                || live_ids.iter().any(|id| key.contains(&format!(":{id}:")))
        });
        before.saturating_sub(self.entries.len())
    }

    /// Drops layer pipelines whose layer is not in `live_ids`. Runs every frame
    /// per output, so the scan is skipped while the live set is unchanged: a
    /// pipeline can only be created while its layer renders, so no dead layer's
    /// entry can appear until a layer departs and the set changes.
    fn retain_live_layers(&mut self, live_ids: &std::collections::HashSet<String>) -> usize {
        let fingerprint = live_set_fingerprint(live_ids);
        if self.swept_live_layers == Some(fingerprint) {
            return 0;
        }
        self.swept_live_layers = Some(fingerprint);
        let before = self.entries.len();
        self.entries.retain(|key, _| {
            !is_layer_pipeline_key(key) || live_ids.iter().any(|id| key_names_layer(key, id))
        });
        before.saturating_sub(self.entries.len())
    }

    fn purge_window(&mut self, window_id: &str) -> usize {
        let before = self.entries.len();
        let window_token = format!(":{window_id}:");
        self.entries.retain(|key, _| {
            !key.starts_with(&format!("winit:window-backdrop:{window_id}:"))
                && !key.starts_with(&format!("winit:protocol-window:{window_id}:"))
                && !key.contains(&window_token)
        });
        before.saturating_sub(self.entries.len())
    }

    fn pipeline<'a>(
        &'a mut self,
        renderer: &GlesRenderer,
        cache_key: String,
    ) -> &'a mut EffectPipelineCache {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let renderer_context_id = renderer.context_id();

        if !self.entries.contains_key(&cache_key)
            && self.entries.len() >= SHARED_EFFECT_PIPELINE_CACHE_LIMIT
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest_key);
        }

        let entry = self
            .entries
            .entry(cache_key)
            .or_insert_with(|| SharedEffectPipelineCache {
                renderer_context_id: renderer_context_id.clone(),
                pipeline: EffectPipelineCache::default(),
                last_used: generation,
            });
        if entry.renderer_context_id != renderer_context_id {
            *entry = SharedEffectPipelineCache {
                renderer_context_id,
                pipeline: EffectPipelineCache::default(),
                last_used: generation,
            };
        } else {
            entry.last_used = generation;
        }
        entry.pipeline.begin_frame();
        &mut entry.pipeline
    }
}

#[derive(Debug, Default)]
struct ShaderProgramCache(Mutex<HashMap<String, GlesPixelProgram>>);
#[derive(Debug, Clone)]
struct BlurShaderPrograms {
    down: BlurProgramInternal,
    up: BlurProgramInternal,
    renderer_context_id: ContextId<GlesTexture>,
}

#[derive(Debug, Default)]
struct BlurShaderProgramCache(Mutex<Option<BlurShaderPrograms>>);
#[derive(Debug, Default)]
struct TextureStageProgramCache(Mutex<HashMap<String, GlesTexProgram>>);
#[derive(Debug)]
struct MultiTextureStageProgram {
    program: ffi::types::GLuint,
    uniform_tex: ffi::types::GLint,
    uniform_texture_size: ffi::types::GLint,
    uniform_content_rect: ffi::types::GLint,
    uniform_frame_rect: ffi::types::GLint,
    /// `effect_frame_radius_phy_px`, `effect_frame_border_phy_px`,
    /// `effect_clip_rect_phy_px`, `effect_clip_radius_phy_px`.
    uniform_frame_shape: [ffi::types::GLint; 4],
    uniform_has_clip: ffi::types::GLint,
    uniform_scale: ffi::types::GLint,
    texture_uniforms: Vec<(String, ffi::types::GLint)>,
    value_uniforms: Vec<(String, ffi::types::GLint)>,
    attrib_vert: ffi::types::GLint,
    renderer_context_id: ContextId<GlesTexture>,
    retired_programs: Arc<Mutex<Vec<ffi::types::GLuint>>>,
}

impl Drop for MultiTextureStageProgram {
    fn drop(&mut self) {
        // The last Arc may be dropped without this program's GL context current.
        // Keep the handle until the owning cache can delete it in that context.
        self.retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(self.program);
    }
}

#[derive(Debug, Default)]
struct MultiTextureStageProgramCache {
    programs: Mutex<HashMap<String, Arc<MultiTextureStageProgram>>>,
    retired_programs: Arc<Mutex<Vec<ffi::types::GLuint>>>,
}

/// Delete retired programs with the cache's GL context current.
///
/// # Safety
/// `gl` must belong to a current context sharing the programs in `retired_programs`.
unsafe fn delete_retired_multi_texture_programs(
    gl: &ffi::Gles2,
    retired_programs: &Mutex<Vec<ffi::types::GLuint>>,
) {
    for program in retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).drain(..) {
        unsafe { gl.DeleteProgram(program) };
    }
}

#[derive(Debug)]
struct DisplayTextureProgram(GlesTexProgram);
#[derive(Debug)]
struct DisplayTextureProgramPreserveAlpha(GlesTexProgram);
#[derive(Debug)]
struct UpsamplingDisplayProgram(GlesTexProgram);
#[derive(Debug)]
struct UpsamplingDisplayProgramPreserveAlpha(GlesTexProgram);
#[derive(Debug)]
struct NoiseSaltProgram(GlesTexProgram);
#[derive(Debug)]
struct DirectionalBlurProgram(GlesTexProgram);
#[derive(Debug)]
struct OpaqueFinishProgram(GlesTexProgram);
#[derive(Debug)]
struct AlphaPreservingFinishProgram(GlesTexProgram);
#[derive(Debug, Default)]
struct ImageTextureCache(Mutex<HashMap<(String, i32, i32), GlesTexture>>);

struct EffectExecutionContext {
    backdrop: GlesTexture,
    xray_backdrop: Option<GlesTexture>,
    layer_source: Option<GlesTexture>,
    popup_source: Option<GlesTexture>,
    size: (i32, i32),
    state_base_size: (i32, i32),
    content_rect: Rectangle<i32, Buffer>,
    /// The frame the effect belongs to (a window's own rect, a decoration
    /// node) in the working texture, with its shape.
    frame: ResolvedEffectFrame,
    named: HashMap<String, GlesTexture>,
    source_signatures: EffectSourceSignatures,
}

/// What an effect belongs to, as the caller knows it: exposed to shaders as
/// `effect.frame_*_phy_px`, `effect.clip_*_phy_px` and `effect.scale`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectFrame {
    /// The frame in the working texture; `None` means the content rect.
    pub rect: Option<Rectangle<i32, Buffer>>,
    /// Corner radii (top-left, top-right, bottom-right, bottom-left), texture pixels.
    pub radius: [f32; 4],
    /// Border widths (top, right, bottom, left), texture pixels.
    pub border: [f32; 4],
    /// The clip ShojiWM applies to the effect, relative to the frame's
    /// top-left, texture pixels.
    pub clip: Option<EffectFrameClip>,
    /// Texture (physical) pixels per logical pixel.
    pub scale: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectFrameClip {
    pub rect: [f32; 4],
    pub radius: [f32; 4],
}

impl EffectFrame {
    /// A frame known only by its rect (or the content rect), at `scale`.
    pub fn plain(rect: Option<Rectangle<i32, Buffer>>, scale: f64) -> Self {
        Self {
            rect,
            radius: [0.0; 4],
            border: [0.0; 4],
            clip: None,
            scale: scale.abs().max(0.0001) as f32,
        }
    }
}

impl Default for EffectFrame {
    fn default() -> Self {
        Self::plain(None, 1.0)
    }
}

/// `EffectFrame` resolved against the working texture of one pipeline run.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ResolvedEffectFrame {
    rect: Rectangle<i32, Buffer>,
    radius: [f32; 4],
    border: [f32; 4],
    /// In working-texture coordinates.
    clip: Option<EffectFrameClip>,
    scale: f32,
}

impl ResolvedEffectFrame {
    fn new(frame: EffectFrame, content_rect: Rectangle<i32, Buffer>) -> Self {
        let rect = frame.rect.unwrap_or(content_rect);
        Self {
            rect,
            radius: frame.radius,
            border: frame.border,
            clip: frame.clip.map(|clip| EffectFrameClip {
                rect: [
                    clip.rect[0] + rect.loc.x as f32,
                    clip.rect[1] + rect.loc.y as f32,
                    clip.rect[2],
                    clip.rect[3],
                ],
                radius: clip.radius,
            }),
            scale: frame.scale,
        }
    }

    /// The same frame in a texture resized from `from` to `to`.
    fn scaled(self, from: (i32, i32), to: (i32, i32)) -> Self {
        let sx = to.0 as f32 / from.0.max(1) as f32;
        let sy = to.1 as f32 / from.1.max(1) as f32;
        let s = sx.min(sy);
        Self {
            rect: scale_effect_rect(self.rect, from, to),
            radius: self.radius.map(|value| value * s),
            border: [
                self.border[0] * sy,
                self.border[1] * sx,
                self.border[2] * sy,
                self.border[3] * sx,
            ],
            clip: self.clip.map(|clip| EffectFrameClip {
                rect: [
                    clip.rect[0] * sx,
                    clip.rect[1] * sy,
                    clip.rect[2] * sx,
                    clip.rect[3] * sy,
                ],
                radius: clip.radius.map(|value| value * s),
            }),
            scale: self.scale * s,
        }
    }
}

/// Content signatures of the subject sources the current pipeline run can sample, as computed
/// by the caller from the scene it captured (element ids, commit counters, geometry). `None`
/// means the caller does not know, which `renderToIfDirty()` treats as "always dirty".
#[derive(Debug, Clone, Copy, Default)]
struct EffectSourceSignatures {
    window: Option<u64>,
    layer: Option<u64>,
    popup: Option<u64>,
}

impl EffectSourceSignatures {
    fn get(&self, dependency: crate::ssd::EffectDependency) -> Option<u64> {
        match dependency {
            crate::ssd::EffectDependency::WindowSource => self.window,
            crate::ssd::EffectDependency::LayerSource => self.layer,
            crate::ssd::EffectDependency::PopupSource => self.popup,
        }
    }
}

/// `SHOJI_RENDER_TO_IF_DIRTY_ALWAYS=1` makes every `renderToIfDirty()` behave like `renderTo()`.
/// A stale result caused by an under-declared `dependsOn` disappears with it set, which is the
/// quickest way to tell that apart from any other rendering problem.
fn render_to_if_dirty_forced() -> bool {
    static FORCED: OnceLock<bool> = OnceLock::new();
    *FORCED.get_or_init(|| {
        std::env::var_os("SHOJI_RENDER_TO_IF_DIRTY_ALWAYS")
            .is_some_and(|value| value != "0" && !value.is_empty())
    })
}

/// `None` when any declared dependency has no known signature (treated as always dirty).
fn render_to_dirty_key(
    dependencies: &[crate::ssd::EffectDependency],
    signatures: &EffectSourceSignatures,
    effect: &CompiledEffect,
    state_size: (i32, i32),
) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for dependency in dependencies {
        dependency.hash(&mut hasher);
        signatures.get(*dependency)?.hash(&mut hasher);
    }
    // Uniform values (including runtime-patched slots) and shader sources live in the effect
    // description, so a change to either re-runs the side pipeline too.
    format!("{effect:?}").hash(&mut hasher);
    state_size.hash(&mut hasher);
    Some(hasher.finish())
}

#[derive(Debug, Clone, Copy)]
struct BlurProgramInternal {
    program: ffi::types::GLuint,
    uniform_tex: ffi::types::GLint,
    uniform_half_pixel: ffi::types::GLint,
    uniform_offset: ffi::types::GLint,
    attrib_vert: ffi::types::GLint,
}

#[derive(Debug, Clone)]
struct BlendProgramInternal {
    program: ffi::types::GLuint,
    uniform_tex: ffi::types::GLint,
    uniform_tex2: ffi::types::GLint,
    uniform_blend_mode: ffi::types::GLint,
    uniform_blend_alpha: ffi::types::GLint,
    attrib_vert: ffi::types::GLint,
}

#[derive(Debug, Clone)]
struct BlendPrograms {
    program: BlendProgramInternal,
    renderer_context_id: ContextId<GlesTexture>,
}

#[derive(Debug, Default)]
struct BlendProgramCache(Mutex<Option<BlendPrograms>>);

#[derive(Debug, Default)]
struct SolidWhiteTextureCache(Mutex<Option<GlesTexture>>);

#[derive(Debug, thiserror::Error)]
pub enum ShaderEffectError {
    #[error("output overlay shader failed to compile; see the compositor shader error report")]
    OverlayShaderFailed,
    #[error("failed to read shader source at {path}: {source}")]
    ReadShader {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("persistent effect state requires an instance pipeline cache")]
    StateRequiresCache,
    #[error("effect input `{input}` is not available in this effect placement")]
    UnavailableInput { input: &'static str },
    #[error("named texture `{name}` was not written by a save() stage before get()")]
    MissingNamedTexture { name: String },
    #[error("effect shader program was compiled for a different renderer context")]
    RendererContextMismatch,
    #[error("failed to decode effect image `{path}`")]
    ImageDecode { path: String },
    #[error(transparent)]
    Gles(#[from] GlesError),
}

impl ShaderEffectElementState {
    pub fn element(
        &mut self,
        renderer: &mut GlesRenderer,
        spec: ShaderEffectSpec,
    ) -> Result<StableShaderEffectElement, ShaderEffectError> {
        if self.last_spec.as_ref() != Some(&spec) {
            self.commit_counter.increment();
            self.last_spec = Some(spec.clone());
        }

        let shader = compile_shader_program(renderer, &spec.shader)?;
        Ok(StableShaderEffectElement {
            shader,
            id: self.id.clone(),
            commit_counter: self.commit_counter,
            area: spec.rect,
            geometry: spec.geometry,
            alpha: f32::from_bits(spec.alpha_bits).clamp(0.0, 1.0),
            additional_uniforms: uniforms_for_spec(&spec),
            kind: Kind::Unspecified,
        })
    }

    /// The cached `layerSource()` capture if its content is still `signature`.
    pub fn cached_layer_source(&self, signature: u64) -> Option<GlesTexture> {
        self.layer_source
            .as_ref()
            .filter(|(cached, _)| *cached == signature)
            .map(|(_, texture)| texture.clone())
    }

    /// Records a new `layerSource()` capture. The element's damage makes the
    /// framebuffer effect re-run its pipeline: the layer is drawn above it,
    /// so the layer's own damage would not.
    pub fn set_layer_source(&mut self, signature: u64, texture: GlesTexture) {
        if self.layer_source.is_some() {
            self.commit_counter.increment();
        }
        self.layer_source = Some((signature, texture));
    }

    /// Makes the next element re-run its pipeline even if nothing below it
    /// changed.
    pub fn invalidate(&mut self) {
        self.commit_counter.increment();
    }

    pub fn backdrop_element(
        &mut self,
        renderer: &mut GlesRenderer,
        spec: ShaderEffectSpec,
    ) -> Result<StableBackdropFramebufferElement, ShaderEffectError> {
        if self.last_spec.as_ref() != Some(&spec) {
            self.commit_counter.increment();
            self.last_spec = Some(spec.clone());
        }

        // Framebuffer effects run their pipeline with DeferToDisplay (no
        // materialize finish pass), so this display program is the only place
        // the effect's alpha mode is applied. Effects declaring
        // `alpha: "preserve"` (e.g. popup blur masks) must keep the
        // pipeline's alpha; forcing it opaque would turn masked-out regions
        // into opaque black.
        let (program, upsample_program) = match spec.shader.alpha {
            crate::ssd::EffectAlphaMode::Preserve => (
                compile_display_texture_program_preserve_alpha(renderer)?,
                compile_upsampling_display_program(renderer, true)?,
            ),
            crate::ssd::EffectAlphaMode::Opaque => (
                compile_display_texture_program(renderer)?,
                compile_upsampling_display_program(renderer, false)?,
            ),
        };
        Ok(StableBackdropFramebufferElement {
            shader: spec.shader,
            program,
            upsample_program,
            id: self.id.clone(),
            commit_counter: self.commit_counter,
            area: spec.rect,
            geometry: spec.geometry,
            framebuffer_regions: spec.framebuffer_regions,
            framebuffer_capture_padding: spec.framebuffer_capture_padding.max(0),
            alpha: f32::from_bits(spec.alpha_bits).clamp(0.0, 1.0),
            render_scale: spec.render_scale,
            clip_rect: spec.clip_rect,
            clip_radius: spec.clip_radius,
            popup_source: None,
            layer_source: None,
            pipeline: self.backdrop_pipeline.clone(),
            frame: spec.frame,
            kind: Kind::Unspecified,
        })
    }
}

impl Element for StableShaderEffectElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit_counter
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(self.area.size.to_f64().to_buffer(1.0, Transform::Normal))
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        let _ = scale;
        self.geometry
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn kind(&self) -> Kind {
        self.kind
    }
}

impl RenderElement<GlesRenderer> for StableShaderEffectElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        frame.render_pixel_shader_to(
            &self.shader,
            src,
            dst,
            self.area.size.to_buffer(1, Transform::Normal),
            Some(damage),
            self.alpha,
            &self.additional_uniforms,
        )
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

impl Element for StableBackdropFramebufferElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit_counter
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(self.area.size.to_f64().to_buffer(1.0, Transform::Normal))
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        let _ = scale;
        self.geometry
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn kind(&self) -> Kind {
        self.kind
    }

    fn is_framebuffer_effect(&self) -> bool {
        true
    }

    fn framebuffer_capture_region(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        // capture_framebuffer samples dst expanded by the blur padding; the
        // damage tracker must treat that whole rect as the capture source so
        // the padding ring is redrawn (below this element) before capture.
        let padding = self.framebuffer_capture_padding.max(0);
        Rectangle::new(
            Point::from((self.geometry.loc.x - padding, self.geometry.loc.y - padding)),
            (
                self.geometry
                    .size
                    .w
                    .saturating_add(padding.saturating_mul(2)),
                self.geometry
                    .size
                    .h
                    .saturating_add(padding.saturating_mul(2)),
            )
                .into(),
        )
    }
}

impl RenderElement<GlesRenderer> for StableBackdropFramebufferElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let Some(cache) = cache else {
            return Ok(());
        };
        let Some(inner) = cache.get::<RefCell<BackdropFramebufferCache>>() else {
            return Ok(());
        };
        let inner = inner.borrow();
        let Some(texture) = inner.rendered.as_ref().or(inner.framebuffer.as_ref()) else {
            return Ok(());
        };
        let upsample = inner.upsample.filter(|_| inner.rendered.is_some());
        let full_size = upsample.map_or_else(|| texture.size(), |upsample| upsample.size);
        let sample_src = inner
            .sample_src
            .unwrap_or_else(|| Rectangle::from_size(full_size.to_f64()));

        let clip_rect = self
            .clip_rect
            .map(|clip| [clip.x, clip.y, clip.width, clip.height])
            .unwrap_or([0.0, 0.0, 0.0, 0.0]);
        let radius = self.clip_radius.max(0.0);
        let uv_offset = [
            sample_src.loc.x as f32 / full_size.w.max(1) as f32,
            sample_src.loc.y as f32 / full_size.h.max(1) as f32,
        ];
        let uv_scale = [
            sample_src.size.w as f32 / full_size.w.max(1) as f32,
            sample_src.size.h as f32 / full_size.h.max(1) as f32,
        ];

        if crate::env_flag!("SHOJI_GAP_DEBUG") {
            // Rate-limited: these run every frame per backdrop element.
            use std::sync::atomic::{AtomicUsize, Ordering};
            static DRAW_LOG_TICK: AtomicUsize = AtomicUsize::new(0);
            if DRAW_LOG_TICK
                .fetch_add(1, Ordering::Relaxed)
                .is_multiple_of(240)
            {
                tracing::info!(
                    dst = ?dst,
                    damage = ?damage,
                    area = ?self.area,
                    geometry = ?self.geometry,
                    clip_rect = ?self.clip_rect,
                    clip_radius = radius,
                    render_scale = self.render_scale,
                    sample_src = ?sample_src,
                    texture_size = ?full_size,
                    uv_offset = ?uv_offset,
                    uv_scale = ?uv_scale,
                    used_rendered = inner.rendered.is_some(),
                    "gap debug framebuffer backdrop display draw"
                );
                if crate::env_flag!("SHOJI_GAP_TEXTURE_READBACK") {
                    // Read the right-edge columns of the pipeline output and
                    // the raw capture. If the output's last column matches the
                    // raw capture instead of blurred content, the blur/effect
                    // chain is not writing that column.
                    let rendered_tex = texture.clone();
                    let capture_tex = inner.framebuffer.clone();
                    let _ = frame.with_context(|gl| unsafe {
                        let mut prev_read_fbo = 0i32;
                        gl.GetIntegerv(ffi::READ_FRAMEBUFFER_BINDING, &mut prev_read_fbo);
                        let fbo = ensure_blur_scratch_fbo(gl);
                        let dump = |label: &str, tex: &GlesTexture| {
                            let size = tex.size();
                            gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, fbo);
                            gl.FramebufferTexture2D(
                                ffi::READ_FRAMEBUFFER,
                                ffi::COLOR_ATTACHMENT0,
                                ffi::TEXTURE_2D,
                                tex.tex_id(),
                                0,
                            );
                            let w = 3.min(size.w);
                            let rows = [size.h / 4, size.h / 2, size.h * 3 / 4];
                            let mut pixels = [0u8; 3 * 4];
                            let mut out: Vec<[[u8; 4]; 3]> = Vec::new();
                            for y in rows {
                                gl.ReadPixels(
                                    size.w - w,
                                    y.clamp(0, size.h - 1),
                                    w,
                                    1,
                                    ffi::RGBA,
                                    ffi::UNSIGNED_BYTE,
                                    pixels.as_mut_ptr().cast(),
                                );
                                let mut row = [[0u8; 4]; 3];
                                for (i, px) in pixels.chunks_exact(4).enumerate() {
                                    row[i] = [px[0], px[1], px[2], px[3]];
                                }
                                out.push(row);
                            }
                            tracing::info!(
                                label,
                                tex_size = ?size,
                                right_edge_rows = ?out,
                                "gap debug texture right-edge readback"
                            );
                        };
                        dump("pipeline-output", &rendered_tex);
                        if let Some(capture_tex) = capture_tex.as_ref() {
                            dump("raw-capture", capture_tex);
                        }
                        gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, prev_read_fbo as u32);
                    });
                }
            }
        }

        let timing =
            begin_gpu_timing_frame_span(frame, "backdrop-display-draw", (dst.size.w, dst.size.h));
        let result = if self.framebuffer_regions.is_empty() {
            self.render_backdrop(
                frame,
                texture,
                upsample,
                sample_src,
                dst,
                damage,
                opaque_regions,
                vec![
                    Uniform::new("uv_offset", uv_offset),
                    Uniform::new("uv_scale", uv_scale),
                    Uniform::new(
                        "rect_size",
                        [self.area.size.w as f32, self.area.size.h as f32],
                    ),
                    Uniform::new("render_scale", self.render_scale.max(1.0)),
                    Uniform::new(
                        "clip_enabled",
                        if clip_rect[2] > 0.0 && clip_rect[3] > 0.0 {
                            1.0f32
                        } else {
                            0.0f32
                        },
                    ),
                    Uniform::new("clip_rect", clip_rect),
                    Uniform::new("clip_radius", [radius, radius, radius, radius]),
                ],
            )
        } else {
            self.draw_framebuffer_regions(
                frame,
                texture,
                upsample,
                full_size,
                sample_src,
                dst,
                damage,
                opaque_regions,
            )
        };
        end_gpu_timing_frame_span(frame, timing);
        result
    }

    fn capture_framebuffer(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), GlesError> {
        let inner = cache.get_or_insert::<RefCell<BackdropFramebufferCache>, _>(|| {
            RefCell::new(BackdropFramebufferCache::default())
        });
        let mut inner = inner.borrow_mut();
        let output_rect = Rectangle::from_size(frame.output_size());
        let padding = self.framebuffer_capture_padding;
        let capture_rect = Rectangle::new(
            Point::from((dst.loc.x - padding, dst.loc.y - padding)),
            (
                dst.size.w.saturating_add(padding.saturating_mul(2)),
                dst.size.h.saturating_add(padding.saturating_mul(2)),
            )
                .into(),
        );
        let actual_capture_rect = match capture_rect.intersection(output_rect) {
            Some(clamped) => clamped,
            None => return Ok(()),
        };
        let render_transform = frame.transformation();
        // On an untransformed output the capture keeps the element's whole padded rect, the part
        // past the output's edge filled with the edge pixels, so its size, and every blur
        // target sized from it, holds while the element slides over the edge instead of being
        // made again each frame.
        let whole_rect = match render_transform {
            Transform::Normal => capture_rect,
            _ => actual_capture_rect,
        };
        let size = Size::<i32, Buffer>::from((whole_rect.size.w, whole_rect.size.h));
        let captured_at = Point::<i32, Buffer>::from((
            actual_capture_rect.loc.x - whole_rect.loc.x,
            actual_capture_rect.loc.y - whole_rect.loc.y,
        ));
        let sample_src = Rectangle::new(
            Point::from((
                (dst.loc.x - whole_rect.loc.x) as f64,
                (dst.loc.y - whole_rect.loc.y) as f64,
            )),
            (dst.size.w as f64, dst.size.h as f64).into(),
        );

        // `dst`/`capture_rect` live in untransformed element space, but the
        // frame target's pixels are laid out in the output-transformed
        // orientation. Map the capture region into framebuffer space for the
        // blit; on transformed outputs the raw pixels are staged in
        // `transformed_scratch` and rendered back upright below.
        let blit_rect = render_transform.transform_rect_in(actual_capture_rect, &output_rect.size);
        let blit_size = Size::<i32, Buffer>::from((blit_rect.size.w, blit_rect.size.h));

        {
            let mut guard = frame.renderer();
            let renderer = guard.as_mut();
            // An error out of here fails the whole frame, and smithay answers that by dropping
            // every swapchain buffer and allocating them again: with video memory full, a
            // missing blur would cost the frame. Without a capture the element draws nothing.
            let scratch_size = (render_transform != Transform::Normal).then_some(blit_size);
            // A damage tracker that has never captured is a one-off render
            // of a frame the output already drew: it gets the output's result.
            if inner.framebuffer.is_none() {
                let context = renderer.context_id();
                let pipeline = self
                    .pipeline
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(last) = pipeline.last_backdrop.as_ref().filter(|last| {
                    last.context == context
                        && last.commit == self.commit_counter
                        && last.capture_size == size
                        && last.dst_size == dst.size
                }) {
                    inner.rendered = Some(last.texture.clone());
                    inner.sample_src = last.sample_src;
                    inner.upsample = last.upsample;
                    return Ok(());
                }
            }
            if let Err(err) =
                ensure_backdrop_capture_textures(renderer, &mut inner, size, scratch_size)
            {
                warn!(
                    ?err,
                    "no memory for a backdrop capture; drawing this frame without the effect"
                );
                *inner = BackdropFramebufferCache::default();
                return Ok(());
            }
            inner.rendered = None;
            inner.sample_src = Some(sample_src);
            inner.upsample = None;
        }

        let framebuffer_texture = inner
            .framebuffer
            .as_ref()
            .expect("framebuffer texture should exist")
            .clone();
        let blit_target_texture = inner
            .transformed_scratch
            .as_ref()
            .unwrap_or(&framebuffer_texture)
            .clone();

        // Reuse the thread-local scratch FBO instead of `glGenFramebuffers`
        // / `glDeleteFramebuffers` per backdrop per frame. See the
        // `BLUR_SCRATCH_FBO` definition for why this is the perf-critical
        // change for NVIDIA proprietary.
        let target_tex_id = blit_target_texture.tex_id();
        frame.with_context(|gl| unsafe {
            with_gpu_timing_gl_span(gl, "backdrop-capture-blit", (blit_size.w, blit_size.h), || {
                while gl.GetError() != ffi::NO_ERROR {}

                let mut current_fbo = 0i32;
                gl.GetIntegerv(ffi::DRAW_FRAMEBUFFER_BINDING, &mut current_fbo as *mut _);
                let mut clear_color = [0.0f32; 4];
                gl.GetFloatv(ffi::COLOR_CLEAR_VALUE, clear_color.as_mut_ptr());
                gl.Disable(ffi::SCISSOR_TEST);

                // The blit must read from the framebuffer this frame is being
                // composited into. Never rely on the ambient READ binding:
                // effect pipelines and snapshot captures running earlier in
                // the same frame leave READ_FRAMEBUFFER pointing at their own
                // offscreen targets (or an older swapchain buffer), and a blit
                // from there silently captures a stale composite — including
                // this element itself and everything above it.
                let mut prev_read_fbo = 0i32;
                gl.GetIntegerv(ffi::READ_FRAMEBUFFER_BINDING, &mut prev_read_fbo as *mut _);
                if prev_read_fbo != current_fbo {
                    use std::sync::atomic::{AtomicUsize, Ordering};
                    static MISMATCH_LOG: AtomicUsize = AtomicUsize::new(0);
                    if MISMATCH_LOG
                        .fetch_add(1, Ordering::Relaxed)
                        .is_multiple_of(120)
                    {
                        tracing::warn!(
                            prev_read_fbo,
                            draw_fbo = current_fbo,
                            "backdrop capture: READ framebuffer was not the frame target; rebinding"
                        );
                    }
                }
                gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, current_fbo as u32);

                let fbo = ensure_blur_scratch_fbo(gl);
                gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);
                gl.FramebufferTexture2D(
                    ffi::DRAW_FRAMEBUFFER,
                    ffi::COLOR_ATTACHMENT0,
                    ffi::TEXTURE_2D,
                    target_tex_id,
                    0,
                );
                let target_size = blit_target_texture.size();
                gl.Viewport(0, 0, target_size.w, target_size.h);
                gl.ClearColor(0.0, 0.0, 0.0, 0.0);
                gl.Clear(ffi::COLOR_BUFFER_BIT);
                gl.BlitFramebuffer(
                    blit_rect.loc.x,
                    blit_rect.loc.y,
                    blit_rect.loc.x + blit_rect.size.w,
                    blit_rect.loc.y + blit_rect.size.h,
                    captured_at.x,
                    captured_at.y,
                    captured_at.x + blit_rect.size.w,
                    captured_at.y + blit_rect.size.h,
                    ffi::COLOR_BUFFER_BIT,
                    ffi::LINEAR,
                );
                if target_size != blit_size {
                    let captured = Rectangle::new(captured_at, blit_size);
                    extend_edges_past(gl, target_tex_id, target_size, captured);
                }
                gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, prev_read_fbo as u32);
                gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, current_fbo as u32);
                gl.ClearColor(
                    clear_color[0],
                    clear_color[1],
                    clear_color[2],
                    clear_color[3],
                );
                gl.Enable(ffi::SCISSOR_TEST);
            });
        })?;

        // On transformed outputs the staged blit holds rotated/flipped pixels;
        // render them back into the capture texture in untransformed element
        // orientation so the effect pipeline and the final composite (both of
        // which operate in element space) see upright content.
        if render_transform != Transform::Normal {
            let mut guard = frame.renderer();
            let renderer = guard.as_mut();
            let mut capture_target = framebuffer_texture.clone();
            unrotate_captured_texture(
                renderer,
                blit_target_texture,
                render_transform.invert(),
                &mut capture_target,
                size,
            )?;
        }

        let sample_src = inner.sample_src;
        let effect_frame = match (self.frame.rect, sample_src) {
            (Some(rect), Some(src)) => EffectFrame {
                rect: Some(Rectangle::new(
                    rect.loc + Point::from((src.loc.x.round() as i32, src.loc.y.round() as i32)),
                    rect.size,
                )),
                ..self.frame
            },
            _ => self.frame,
        };
        let mut guard = frame.renderer();
        let renderer = guard.as_mut();
        let mut instance = self
            .pipeline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pipeline = instance.begin_frame(renderer);
        let result = if let Some((layer_source, signature)) = self.layer_source.clone() {
            apply_effect_pipeline_cached_with_layer_source_and_finish_mode(
                renderer,
                framebuffer_texture,
                layer_source,
                signature,
                (size.w, size.h),
                sample_src,
                Some((dst.size.w, dst.size.h)),
                &self.shader,
                effect_frame,
                pipeline,
                BackdropFinishMode::DeferToDisplay,
            )
        } else if let Some(popup_source) = self.popup_source.clone() {
            apply_effect_pipeline_cached_with_popup_source_and_finish_mode(
                renderer,
                framebuffer_texture,
                None,
                popup_source,
                (size.w, size.h),
                sample_src,
                Some((dst.size.w, dst.size.h)),
                &self.shader,
                effect_frame,
                pipeline,
                BackdropFinishMode::DeferToDisplay,
            )
        } else {
            apply_effect_pipeline_cached_with_finish_mode(
                renderer,
                framebuffer_texture,
                None,
                (size.w, size.h),
                sample_src,
                Some((dst.size.w, dst.size.h)),
                &self.shader,
                effect_frame,
                pipeline,
                BackdropFinishMode::DeferToDisplay,
            )
        };
        let upsample = DEFERRED_UPSAMPLE.with(|slot| slot.take());
        match result {
            Ok(texture) => {
                inner.upsample = upsample;
                inner.sample_src = if texture.size() == size || inner.upsample.is_some() {
                    sample_src
                } else {
                    Some(Rectangle::from_size(texture.size().to_f64()))
                };
                instance.last_backdrop = Some(LastBackdrop {
                    context: renderer.context_id(),
                    commit: self.commit_counter,
                    capture_size: size,
                    dst_size: dst.size,
                    texture: texture.clone(),
                    sample_src: inner.sample_src,
                    upsample: inner.upsample,
                });
                inner.rendered = Some(texture);
            }
            Err(err) => {
                warn!(
                    ?err,
                    "failed to render backdrop framebuffer effect pipeline"
                );
            }
        }

        Ok(())
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

impl StableBackdropFramebufferElement {
    /// Draws `src`, in the capture's coordinates, of the pipeline's result, finishing the blur
    /// on the way when the result left its last upsample out.
    #[allow(clippy::too_many_arguments)]
    fn render_backdrop(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        texture: &GlesTexture,
        upsample: Option<DeferredUpsample>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        mut uniforms: Vec<Uniform<'static>>,
    ) -> Result<(), GlesError> {
        let (program, src) = match upsample {
            None => (&self.program, src),
            Some(upsample) => {
                let level = texture.size();
                let x = f64::from(level.w) / f64::from(upsample.size.w.max(1));
                let y = f64::from(level.h) / f64::from(upsample.size.h.max(1));
                uniforms.push(Uniform::new("upsample_half_pixel", upsample.half_pixel));
                uniforms.push(Uniform::new("upsample_offset", upsample.offset));
                let src = Rectangle::new(
                    Point::from((src.loc.x * x, src.loc.y * y)),
                    (src.size.w * x, src.size.h * y).into(),
                );
                (&self.upsample_program, src)
            }
        };
        frame.render_texture_from_to(
            texture,
            src,
            dst,
            damage,
            opaque_regions,
            Transform::Normal,
            self.alpha,
            Some(program),
            &uniforms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_framebuffer_regions(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        texture: &GlesTexture,
        upsample: Option<DeferredUpsample>,
        full_size: Size<i32, Buffer>,
        sample_src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        let full_geometry = Rectangle::from_size(self.geometry.size);
        for region in &self.framebuffer_regions {
            let region_geometry =
                scale_physical_subrect(region.geometry, full_geometry.size, dst.size);
            let Some(region_damage) = relative_intersections(damage, region_geometry) else {
                continue;
            };
            let region_opaque =
                relative_intersections(opaque_regions, region_geometry).unwrap_or_default();
            let src = scale_buffer_subrect(sample_src, region.geometry, full_geometry.size);
            // The element clip is expressed in element-area space; each region
            // draw uses region-local coordinates (rect_size = region.area.size),
            // so translate the clip by the region's offset within the element.
            let clip_rect = self
                .clip_rect
                .map(|clip| {
                    [
                        clip.x - region.area.loc.x as f32,
                        clip.y - region.area.loc.y as f32,
                        clip.width,
                        clip.height,
                    ]
                })
                .unwrap_or([0.0, 0.0, 0.0, 0.0]);
            let radius = self.clip_radius.max(0.0);
            let uv_offset = [
                src.loc.x as f32 / full_size.w.max(1) as f32,
                src.loc.y as f32 / full_size.h.max(1) as f32,
            ];
            let uv_scale = [
                src.size.w as f32 / full_size.w.max(1) as f32,
                src.size.h as f32 / full_size.h.max(1) as f32,
            ];
            self.render_backdrop(
                frame,
                texture,
                upsample,
                src,
                Rectangle::new(dst.loc + region_geometry.loc, region_geometry.size),
                &region_damage,
                &region_opaque,
                vec![
                    Uniform::new("uv_offset", uv_offset),
                    Uniform::new("uv_scale", uv_scale),
                    Uniform::new(
                        "rect_size",
                        [region.area.size.w as f32, region.area.size.h as f32],
                    ),
                    Uniform::new("render_scale", self.render_scale.max(1.0)),
                    Uniform::new(
                        "clip_enabled",
                        if clip_rect[2] > 0.0 && clip_rect[3] > 0.0 {
                            1.0f32
                        } else {
                            0.0f32
                        },
                    ),
                    Uniform::new("clip_rect", clip_rect),
                    Uniform::new("clip_radius", [radius, radius, radius, radius]),
                ],
            )?;
        }
        Ok(())
    }
}

pub(crate) fn framebuffer_capture_padding(effect: &CompiledEffect, render_scale: f32) -> i32 {
    ((effect.capture_padding.max(0) as f32) * render_scale.max(1.0)).ceil() as i32
}

fn scale_physical_subrect(
    rect: Rectangle<i32, Physical>,
    source_size: Size<i32, Physical>,
    target_size: Size<i32, Physical>,
) -> Rectangle<i32, Physical> {
    let scale_edge = |value: i32, source: i32, target: i32| {
        if source <= 0 {
            0
        } else {
            ((value as f64) * target as f64 / source as f64).round() as i32
        }
    };
    let left = scale_edge(rect.loc.x, source_size.w, target_size.w);
    let top = scale_edge(rect.loc.y, source_size.h, target_size.h);
    let right = scale_edge(rect.loc.x + rect.size.w, source_size.w, target_size.w);
    let bottom = scale_edge(rect.loc.y + rect.size.h, source_size.h, target_size.h);
    Rectangle::new(
        Point::from((left, top)),
        (right - left, bottom - top).into(),
    )
}

fn scale_buffer_subrect(
    source: Rectangle<f64, Buffer>,
    rect: Rectangle<i32, Physical>,
    full_size: Size<i32, Physical>,
) -> Rectangle<f64, Buffer> {
    let scale_edge = |value: i32, offset: f64, source_size: f64, target_size: i32| {
        if target_size <= 0 {
            offset
        } else {
            offset + value as f64 * source_size / target_size as f64
        }
    };
    let left = scale_edge(rect.loc.x, source.loc.x, source.size.w, full_size.w);
    let top = scale_edge(rect.loc.y, source.loc.y, source.size.h, full_size.h);
    let right = scale_edge(
        rect.loc.x + rect.size.w,
        source.loc.x,
        source.size.w,
        full_size.w,
    );
    let bottom = scale_edge(
        rect.loc.y + rect.size.h,
        source.loc.y,
        source.size.h,
        full_size.h,
    );
    Rectangle::new(
        Point::from((left, top)),
        (right - left, bottom - top).into(),
    )
}

pub(crate) fn relative_intersections(
    rects: &[Rectangle<i32, Physical>],
    region: Rectangle<i32, Physical>,
) -> Option<Vec<Rectangle<i32, Physical>>> {
    let intersections: Vec<_> = rects
        .iter()
        .filter_map(|rect| rect.intersection(region))
        .map(|mut rect| {
            rect.loc -= region.loc;
            rect
        })
        .collect();
    (!intersections.is_empty()).then_some(intersections)
}

impl Element for StableBackdropTextureElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit_counter
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.src
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        let _ = scale;
        self.geometry
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn kind(&self) -> Kind {
        self.kind
    }
}

impl RenderElement<GlesRenderer> for StableBackdropTextureElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let clip_rect = self
            .clip_rect
            .map(|clip| [clip.x, clip.y, clip.width, clip.height])
            .unwrap_or([0.0, 0.0, 0.0, 0.0]);
        let radius = self.clip_radius.max(0.0);

        let timing =
            begin_gpu_timing_frame_span(frame, "backdrop-display-draw", (dst.size.w, dst.size.h));
        let result = frame.render_texture_from_to(
            &self.texture,
            src,
            dst,
            damage,
            opaque_regions,
            Transform::Normal,
            self.alpha,
            Some(&self.program),
            &[
                Uniform::new("uv_offset", self.uv_offset),
                Uniform::new("uv_scale", self.uv_scale),
                Uniform::new(
                    "rect_size",
                    [self.area.size.w as f32, self.area.size.h as f32],
                ),
                Uniform::new("render_scale", self.render_scale.max(1.0)),
                Uniform::new(
                    "clip_enabled",
                    if clip_rect[2] > 0.0 && clip_rect[3] > 0.0 {
                        1.0f32
                    } else {
                        0.0f32
                    },
                ),
                Uniform::new("clip_rect", clip_rect),
                Uniform::new("clip_radius", [radius, radius, radius, radius]),
            ],
        );
        end_gpu_timing_frame_span(frame, timing);
        result
    }
}

impl StableBackdropTextureElement {
    pub fn debug_label(&self) -> &str {
        &self.debug_label
    }
}

pub(crate) fn shader_uniform_type(
    value: &ShaderUniformValue,
) -> smithay::backend::renderer::gles::UniformType {
    match value {
        ShaderUniformValue::Float(_) | ShaderUniformValue::FloatArray(_) => {
            smithay::backend::renderer::gles::UniformType::_1f
        }
        ShaderUniformValue::Vec2(_) | ShaderUniformValue::Vec2Array(_) => {
            smithay::backend::renderer::gles::UniformType::_2f
        }
        ShaderUniformValue::Vec3(_) | ShaderUniformValue::Vec3Array(_) => {
            smithay::backend::renderer::gles::UniformType::_3f
        }
        ShaderUniformValue::Vec4(_) | ShaderUniformValue::Vec4Array(_) => {
            smithay::backend::renderer::gles::UniformType::_4f
        }
    }
}

pub(crate) fn append_shader_uniform_names(
    uniforms: &mut Vec<UniformName>,
    name: &str,
    value: &ShaderUniformValue,
) {
    let ty = shader_uniform_type(value);
    let array_len = match value {
        ShaderUniformValue::FloatArray(values) => Some(values.len()),
        ShaderUniformValue::Vec2Array(values) => Some(values.len()),
        ShaderUniformValue::Vec3Array(values) => Some(values.len()),
        ShaderUniformValue::Vec4Array(values) => Some(values.len()),
        _ => None,
    };
    if let Some(array_len) = array_len {
        uniforms
            .extend((0..array_len).map(|index| UniformName::new(format!("{name}[{index}]"), ty)));
    } else {
        uniforms.push(UniformName::new(name.to_owned(), ty));
    }
}

pub(crate) fn append_shader_uniform_values(
    uniforms: &mut Vec<Uniform<'static>>,
    name: &str,
    value: &ShaderUniformValue,
) {
    match value {
        ShaderUniformValue::Float(value) => {
            uniforms.push(Uniform::new(name.to_owned(), *value));
        }
        ShaderUniformValue::Vec2(value) => {
            uniforms.push(Uniform::new(name.to_owned(), *value));
        }
        ShaderUniformValue::Vec3(value) => {
            uniforms.push(Uniform::new(name.to_owned(), *value));
        }
        ShaderUniformValue::Vec4(value) => {
            uniforms.push(Uniform::new(name.to_owned(), *value));
        }
        ShaderUniformValue::FloatArray(values) => {
            uniforms.extend(
                values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| Uniform::new(format!("{name}[{index}]"), *value)),
            );
        }
        ShaderUniformValue::Vec2Array(values) => {
            uniforms.extend(
                values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| Uniform::new(format!("{name}[{index}]"), *value)),
            );
        }
        ShaderUniformValue::Vec3Array(values) => {
            uniforms.extend(
                values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| Uniform::new(format!("{name}[{index}]"), *value)),
            );
        }
        ShaderUniformValue::Vec4Array(values) => {
            uniforms.extend(
                values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| Uniform::new(format!("{name}[{index}]"), *value)),
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Config-caused effect failures must never take the session down.
//
// Everything in an effect description comes from the user's config: shader files, texture
// names, inputs. A GLSL typo used to surface as `GlesError::ShaderCompileError`, travel up
// through `render_surface` and end the compositor — at startup too, which made the session
// unbootable until the file was fixed from a TTY. Instead:
//   * a shader that cannot be read or compiled is replaced by a harmless stand-in with the same
//     entry point (identity for texture stages, transparent for pixel shaders), cached like the
//     real program so it is not recompiled every frame, and retried once the file changes;
//   * any other failing pipeline stage is skipped for that run;
//   * every such failure is queued here, and the backends show it on the config-error overlay.
// ---------------------------------------------------------------------------------------------

type ShaderFileStamp = Option<(std::time::SystemTime, u64)>;

struct FailedShader {
    /// Stamp of the shader file when it failed; a different stamp means "try again".
    stamp: ShaderFileStamp,
    message: String,
    /// False after a config reload until the key is requested again. The key is derived from
    /// the shader's path, so a config that was fixed by pointing at a different file never asks
    /// for the old key again; without this its failure stayed on the overlay forever. An
    /// unconfirmed entry is not shown and is rebuilt (not served from cache) on its next use.
    confirmed: bool,
}

struct BuiltShader {
    stamp: ShaderFileStamp,
    verified: bool,
}

thread_local! {
    /// Pipeline failures seen since the last config reload (deduplicated).
    static REPORTED_EFFECT_ERRORS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Program cache key -> the failed build of that shader. An entry lives as long as the
    /// stand-in is cached under that key, and the overlay text is derived from the entries that
    /// are `confirmed`: fixing the file removes the entry, and with it the message.
    static FAILED_SHADERS: RefCell<HashMap<String, FailedShader>> =
        RefCell::new(HashMap::new());
    /// The set of current effect failures changed since the backend last looked.
    static EFFECT_ERRORS_DIRTY: Cell<bool> = const { Cell::new(false) };
    /// Program cache key -> stamp of the shader file the cached (successfully built) program
    /// was compiled from, and whether that stamp was checked since the last config reload.
    /// Checked once per reload so that editing only a `.frag` file and reloading rebuilds the
    /// program, without a `stat` on every cache hit.
    static BUILT_SHADERS: RefCell<HashMap<String, BuiltShader>> = RefCell::new(HashMap::new());
    /// Set whenever a compile function hands out a stand-in program.
    static STAND_IN_SHADER_USED: Cell<bool> = const { Cell::new(false) };
    /// Nesting depth of `run_effect_pipeline` (sub-pipelines of `unit()` / `renderTo()`).
    static EFFECT_PIPELINE_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// Set by a framebuffer backdrop's pipeline run that ended on a blur and left its last
    /// upsample to the display draw.
    static DEFERRED_UPSAMPLE: Cell<Option<DeferredUpsample>> = const { Cell::new(None) };
}

/// The last upsample of a dual-Kawase blur, done by the display draw instead of a pass of its
/// own: the pipeline's result is then the pyramid level one below `size`, and no blurred copy
/// at the capture's size is kept.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DeferredUpsample {
    /// The capture's size, the level the upsample would have written.
    size: Size<i32, Buffer>,
    half_pixel: [f32; 2],
    offset: f32,
}

const FALLBACK_TEXTURE_SHADER: &str =
    "vec4 shader_main(EffectContext effect) { return texture2D(tex, effect.texture_uv); }\n";
const FALLBACK_PIXEL_SHADER: &str =
    "vec4 shader_main(EffectContext effect) { return vec4(0.0); }\n";

/// `None`: nothing changed since the last call. `Some(None)`: there are no effect failures
/// (any more). `Some(Some(text))`: the current failures, for the config-error overlay.
pub fn take_effect_error_update() -> Option<Option<String>> {
    if !EFFECT_ERRORS_DIRTY.with(|dirty| dirty.replace(false)) {
        return None;
    }
    let mut messages = FAILED_SHADERS.with(|failed| {
        let failed = failed.borrow();
        let mut entries = failed.iter().collect::<Vec<_>>();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        entries
            .into_iter()
            .filter(|(_, failure)| failure.confirmed)
            .map(|(_, failure)| failure.message.clone())
            .collect::<Vec<_>>()
    });
    // The same file can fail under several cache keys (one per uniform/texture layout, and one
    // per GPU).
    messages.sort();
    messages.dedup();
    let mut pipeline_errors = REPORTED_EFFECT_ERRORS
        .with(|reported| reported.borrow().iter().cloned().collect::<Vec<_>>());
    pipeline_errors.sort();
    messages.extend(pipeline_errors);
    Some((!messages.is_empty()).then(|| messages.join("\n\n")))
}

/// Forget the pipeline failures seen so far: a config reload may have fixed them, and the ones
/// that are still there report themselves again on the next frame.
pub fn reset_effect_error_reports() {
    REPORTED_EFFECT_ERRORS.with(|reported| reported.borrow_mut().clear());
    // Shader failures too: the reloaded config may no longer use those shaders at all. The ones
    // it still uses are rebuilt on their next use and confirm themselves again if still broken.
    FAILED_SHADERS.with(|failed| {
        for failure in failed.borrow_mut().values_mut() {
            failure.confirmed = false;
        }
    });
    // The reload may come from an edit to a shader file alone: recheck every built program.
    BUILT_SHADERS.with(|built| {
        for shader in built.borrow_mut().values_mut() {
            shader.verified = false;
        }
    });
    EFFECT_ERRORS_DIRTY.with(|dirty| dirty.set(true));
}

fn report_effect_error(message: String) {
    let first_time =
        REPORTED_EFFECT_ERRORS.with(|reported| reported.borrow_mut().insert(message.clone()));
    if first_time {
        warn!(%message, "effect failed; continuing without it");
        EFFECT_ERRORS_DIRTY.with(|dirty| dirty.set(true));
    }
}

fn shader_file_stamp(path: &str) -> ShaderFileStamp {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

/// True when the program cached under `cache_key` should be dropped and the shader built again:
/// it is a stand-in and the shader file has changed since it failed, or it was built from a
/// shader file that has changed since (checked once per config reload).
pub(crate) fn cached_shader_is_outdated(renderer: &GlesRenderer, cache_key: &str, path: &str) -> bool {
    shader_record_is_outdated(&shader_record_key(renderer, cache_key), path)
}

/// The programs are cached per GL context, so their build records are too: a reload checked
/// by one GPU's renderer must still rebuild the other's.
fn shader_record_key(renderer: &GlesRenderer, cache_key: &str) -> String {
    format!(
        "{:x}#{cache_key}",
        renderer.egl_context().get_context_handle() as usize
    )
}

fn shader_record_is_outdated(cache_key: &str, path: &str) -> bool {
    let unverified = BUILT_SHADERS.with(|built| {
        built
            .borrow()
            .get(cache_key)
            .and_then(|shader| (!shader.verified).then_some(shader.stamp))
    });
    if let Some(stamp) = unverified {
        let current = shader_file_stamp(path);
        return BUILT_SHADERS.with(|built| {
            let mut built = built.borrow_mut();
            if stamp == current {
                if let Some(shader) = built.get_mut(cache_key) {
                    shader.verified = true;
                }
                false
            } else {
                built.remove(cache_key);
                true
            }
        });
    }
    let recorded = FAILED_SHADERS.with(|failed| {
        failed
            .borrow()
            .get(cache_key)
            .map(|failure| (failure.stamp, failure.confirmed))
    });
    match recorded {
        Some((stamp, confirmed)) if !confirmed || stamp != shader_file_stamp(path) => {
            FAILED_SHADERS.with(|failed| failed.borrow_mut().remove(cache_key));
            EFFECT_ERRORS_DIRTY.with(|dirty| dirty.set(true));
            true
        }
        Some(_) => {
            // Still broken: the cached program for this key is the stand-in.
            STAND_IN_SHADER_USED.with(|used| used.set(true));
            false
        }
        None => false,
    }
}

/// The driver's compile log for `wrapped`, with line numbers translated to lines of the user's
/// own file (the wrapper prepends a header, so the driver's numbers are off by its length).
fn shader_compile_log(
    renderer: &mut GlesRenderer,
    wrapped: &str,
    user_source: &str,
    path: &str,
) -> Option<String> {
    let full = if wrapped.trim_start().starts_with("#version") {
        wrapped.to_owned()
    } else {
        format!("#version 100\n{wrapped}")
    };
    let header_lines = full
        .find(user_source)
        .map(|offset| full[..offset].matches('\n').count())?;
    let source = CString::new(full).ok()?;
    let log = renderer
        .with_context(|gl| unsafe {
            let shader = gl.CreateShader(ffi::FRAGMENT_SHADER);
            gl.ShaderSource(shader, 1, &source.as_ptr(), std::ptr::null());
            gl.CompileShader(shader);
            let mut length = 0;
            gl.GetShaderiv(shader, ffi::INFO_LOG_LENGTH, &mut length);
            let mut buffer = vec![0u8; length.max(1) as usize];
            let mut written = 0;
            gl.GetShaderInfoLog(shader, length, &mut written, buffer.as_mut_ptr().cast());
            gl.DeleteShader(shader);
            buffer.truncate(written.max(0) as usize);
            String::from_utf8_lossy(&buffer).into_owned()
        })
        .ok()?;
    let user_lines = user_source.lines().count();
    let translated = log
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            // Mesa: "0:44(1): error: ...". Other drivers: "ERROR: 0:44: ...".
            let after_unit = line.find("0:").map(|index| &line[index + 2..]);
            let number = after_unit.and_then(|rest| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse::<usize>().ok()
            });
            match number.and_then(|number| number.checked_sub(header_lines)) {
                Some(user_line) if (1..=user_lines).contains(&user_line) => {
                    format!("{path}:{user_line}: {}", line.trim())
                }
                _ => line.trim().to_owned(),
            }
        })
        .collect::<Vec<_>>();
    (!translated.is_empty()).then(|| translated.join("\n"))
}

/// Builds the program for the shader at `path`; on any failure reports it and builds the
/// stand-in from `fallback_source` instead. `compile` receives the user-level source (it does
/// the wrapping itself); `wrap` is the same wrapping, used only to fetch a readable compile log.
pub(crate) fn compile_shader_or_fallback<P>(
    renderer: &mut GlesRenderer,
    cache_key: &str,
    path: &str,
    fallback_source: &'static str,
    wrap: impl Fn(&str) -> String,
    mut compile: impl FnMut(&mut GlesRenderer, &str) -> Result<P, ShaderEffectError>,
) -> Result<P, ShaderEffectError> {
    let record_key = shader_record_key(renderer, cache_key);
    let cache_key = record_key.as_str();
    let stamp = shader_file_stamp(path);
    let failure = match fs::read_to_string(path) {
        Ok(source) => match compile(renderer, &source) {
            Ok(program) => {
                BUILT_SHADERS.with(|built| {
                    built.borrow_mut().insert(
                        cache_key.to_owned(),
                        BuiltShader {
                            stamp,
                            verified: true,
                        },
                    )
                });
                if FAILED_SHADERS
                    .with(|failed| failed.borrow_mut().remove(cache_key))
                    .is_some()
                {
                    EFFECT_ERRORS_DIRTY.with(|dirty| dirty.set(true));
                }
                return Ok(program);
            }
            Err(error) => {
                let log = shader_compile_log(renderer, &wrap(&source), &source, path)
                    .unwrap_or_else(|| error.to_string());
                format!("shader {path} failed to compile:\n{log}")
            }
        },
        Err(error) => format!("shader {path} could not be read: {error}"),
    };
    let message = format!("{failure}\nThe effect using it is disabled until the file is fixed.");
    warn!(%message, "shader failed to build; continuing without it");
    FAILED_SHADERS.with(|failed| {
        failed.borrow_mut().insert(
            cache_key.to_owned(),
            FailedShader {
                stamp,
                message,
                confirmed: true,
            },
        )
    });
    EFFECT_ERRORS_DIRTY.with(|dirty| dirty.set(true));
    STAND_IN_SHADER_USED.with(|used| used.set(true));
    compile(renderer, fallback_source)
}

fn compile_shader_program(
    renderer: &mut GlesRenderer,
    shader: &CompiledEffect,
) -> Result<GlesPixelProgram, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<ShaderProgramCache>()
        .is_none()
    {
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(ShaderProgramCache::default);
    }

    let shader_module = shader
        .last_shader_stage()
        .expect("pixel shader effects should always have a final shader stage");
    let mut cache_key = format!("pixel:{}", shader_module.shader.path);
    for (name, value) in &shader_module.uniforms {
        let kind = value.shape_key();
        cache_key.push(':');
        cache_key.push_str(name);
        cache_key.push(':');
        cache_key.push_str(&kind);
    }
    if cached_shader_is_outdated(renderer, &cache_key, &shader_module.shader.path) {
        renderer
            .egl_context()
            .user_data()
            .get::<ShaderProgramCache>()
            .expect("shader effect cache should be initialized")
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&cache_key);
    }
    if let Some(program) = renderer
        .egl_context()
        .user_data()
        .get::<ShaderProgramCache>()
        .expect("shader effect cache should be initialized")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&cache_key)
        .cloned()
    {
        return Ok(program);
    }

    let mut uniform_names = vec![
        UniformName::new(
            "render_scale",
            smithay::backend::renderer::gles::UniformType::_1f,
        ),
        UniformName::new(
            "clip_enabled",
            smithay::backend::renderer::gles::UniformType::_1f,
        ),
        UniformName::new(
            "clip_rect",
            smithay::backend::renderer::gles::UniformType::_4f,
        ),
        UniformName::new(
            "clip_radius",
            smithay::backend::renderer::gles::UniformType::_4f,
        ),
    ];
    uniform_names.extend(effect_context_uniform_names());
    for (name, value) in &shader_module.uniforms {
        append_shader_uniform_names(&mut uniform_names, name, value);
    }
    let program = compile_shader_or_fallback(
        renderer,
        &cache_key,
        &shader_module.shader.path,
        FALLBACK_PIXEL_SHADER,
        wrap_pixel_shader_source,
        |renderer, source| {
            Ok(renderer
                .compile_custom_pixel_shader(wrap_pixel_shader_source(source), &uniform_names)?)
        },
    )?;
    renderer
        .egl_context()
        .user_data()
        .get::<ShaderProgramCache>()
        .expect("shader effect cache should be initialized")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(cache_key, program.clone());
    Ok(program)
}

pub fn compile_backdrop_shader_program(
    renderer: &mut GlesRenderer,
    shader: &ShaderModule,
) -> Result<GlesTexProgram, ShaderEffectError> {
    compile_texture_program(renderer, &shader.path, "display", true, None)
}

fn compile_display_texture_program(
    renderer: &mut GlesRenderer,
) -> Result<GlesTexProgram, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<DisplayTextureProgram>()
        .is_none()
    {
        let program = renderer.compile_custom_texture_shader(
            wrap_backdrop_shader_source(
                r#"
vec4 shader_main(EffectContext effect) {
    vec4 color = texture2D(tex, effect.texture_uv);
    color.a = 1.0;
    return color;
}
"#,
            ),
            &[
                UniformName::new(
                    "uv_offset",
                    smithay::backend::renderer::gles::UniformType::_2f,
                ),
                UniformName::new(
                    "uv_scale",
                    smithay::backend::renderer::gles::UniformType::_2f,
                ),
                UniformName::new(
                    "rect_size",
                    smithay::backend::renderer::gles::UniformType::_2f,
                ),
                UniformName::new(
                    "render_scale",
                    smithay::backend::renderer::gles::UniformType::_1f,
                ),
                UniformName::new(
                    "clip_enabled",
                    smithay::backend::renderer::gles::UniformType::_1f,
                ),
                UniformName::new(
                    "clip_rect",
                    smithay::backend::renderer::gles::UniformType::_4f,
                ),
                UniformName::new(
                    "clip_radius",
                    smithay::backend::renderer::gles::UniformType::_4f,
                ),
            ],
        )?;
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(|| DisplayTextureProgram(program));
    }

    Ok(renderer
        .egl_context()
        .user_data()
        .get::<DisplayTextureProgram>()
        .expect("display texture shader should be initialized")
        .0
        .clone())
}

// Same as compile_display_texture_program but keeps the texture's alpha
// channel. Used for effects whose pipeline intentionally produces transparent
// regions (e.g. layer-source masks).
//
// The pipeline's output is premultiplied, and the wrapper premultiplies what
// shader_main returns: undo it here, or partially covered pixels get alpha
// twice and darken (a dark rim around antialiased effect edges).
fn compile_display_texture_program_preserve_alpha(
    renderer: &mut GlesRenderer,
) -> Result<GlesTexProgram, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<DisplayTextureProgramPreserveAlpha>()
        .is_none()
    {
        let program = renderer.compile_custom_texture_shader(
            wrap_backdrop_shader_source(
                r#"
vec4 shader_main(EffectContext effect) {
    vec4 color = texture2D(tex, effect.texture_uv);
    if (color.a <= 0.0)
        return vec4(0.0);
    return vec4(color.rgb / color.a, color.a);
}
"#,
            ),
            &[
                UniformName::new(
                    "uv_offset",
                    smithay::backend::renderer::gles::UniformType::_2f,
                ),
                UniformName::new(
                    "uv_scale",
                    smithay::backend::renderer::gles::UniformType::_2f,
                ),
                UniformName::new(
                    "rect_size",
                    smithay::backend::renderer::gles::UniformType::_2f,
                ),
                UniformName::new(
                    "render_scale",
                    smithay::backend::renderer::gles::UniformType::_1f,
                ),
                UniformName::new(
                    "clip_enabled",
                    smithay::backend::renderer::gles::UniformType::_1f,
                ),
                UniformName::new(
                    "clip_rect",
                    smithay::backend::renderer::gles::UniformType::_4f,
                ),
                UniformName::new(
                    "clip_radius",
                    smithay::backend::renderer::gles::UniformType::_4f,
                ),
            ],
        )?;
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(|| DisplayTextureProgramPreserveAlpha(program));
    }

    Ok(renderer
        .egl_context()
        .user_data()
        .get::<DisplayTextureProgramPreserveAlpha>()
        .expect("display texture shader should be initialized")
        .0
        .clone())
}

/// The display programs above with the blur's last upsample (`backdrop_blur_up.frag`) in
/// place of their one sample, for a pipeline result that is the level below the capture.
fn compile_upsampling_display_program(
    renderer: &mut GlesRenderer,
    preserve_alpha: bool,
) -> Result<GlesTexProgram, ShaderEffectError> {
    let cached = if preserve_alpha {
        renderer
            .egl_context()
            .user_data()
            .get::<UpsamplingDisplayProgramPreserveAlpha>()
            .map(|program| program.0.clone())
    } else {
        renderer
            .egl_context()
            .user_data()
            .get::<UpsamplingDisplayProgram>()
            .map(|program| program.0.clone())
    };
    if let Some(program) = cached {
        return Ok(program);
    }
    let finish = if preserve_alpha {
        "if (color.a <= 0.0)\n        return vec4(0.0);\n    return vec4(color.rgb / color.a, color.a);"
    } else {
        "color.a = 1.0;\n    return color;"
    };
    let source = format!(
        r#"
uniform vec2 upsample_half_pixel;
uniform float upsample_offset;

vec4 upsampled(vec2 uv) {{
    vec2 o = upsample_half_pixel * upsample_offset;
    vec4 sum = vec4(0.0);
    sum += texture2D(tex, uv + vec2(-o.x * 2.0, 0.0));
    sum += texture2D(tex, uv + vec2( o.x * 2.0, 0.0));
    sum += texture2D(tex, uv + vec2(0.0, -o.y * 2.0));
    sum += texture2D(tex, uv + vec2(0.0,  o.y * 2.0));
    sum += texture2D(tex, uv + vec2(-o.x,  o.y)) * 2.0;
    sum += texture2D(tex, uv + vec2( o.x,  o.y)) * 2.0;
    sum += texture2D(tex, uv + vec2(-o.x, -o.y)) * 2.0;
    sum += texture2D(tex, uv + vec2( o.x, -o.y)) * 2.0;
    return sum / 12.0;
}}

vec4 shader_main(EffectContext effect) {{
    vec4 color = upsampled(effect.texture_uv);
    {finish}
}}
"#
    );
    use smithay::backend::renderer::gles::UniformType;
    let program = renderer.compile_custom_texture_shader(
        wrap_backdrop_shader_source(&source),
        &[
            UniformName::new("uv_offset", UniformType::_2f),
            UniformName::new("uv_scale", UniformType::_2f),
            UniformName::new("rect_size", UniformType::_2f),
            UniformName::new("render_scale", UniformType::_1f),
            UniformName::new("clip_enabled", UniformType::_1f),
            UniformName::new("clip_rect", UniformType::_4f),
            UniformName::new("clip_radius", UniformType::_4f),
            UniformName::new("upsample_half_pixel", UniformType::_2f),
            UniformName::new("upsample_offset", UniformType::_1f),
        ],
    )?;
    let user_data = renderer.egl_context().user_data();
    if preserve_alpha {
        user_data.insert_if_missing(|| UpsamplingDisplayProgramPreserveAlpha(program.clone()));
    } else {
        user_data.insert_if_missing(|| UpsamplingDisplayProgram(program.clone()));
    }
    Ok(program)
}

fn compile_noise_salt_program(
    renderer: &mut GlesRenderer,
) -> Result<GlesTexProgram, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<NoiseSaltProgram>()
        .is_none()
    {
        let program = renderer.compile_custom_texture_shader(
            wrap_texture_stage_source(include_str!("noise_salt.frag")),
            &{
                let mut names = effect_context_uniform_names();
                names.push(UniformName::new(
                    "noise_amount",
                    smithay::backend::renderer::gles::UniformType::_1f,
                ));
                names
            },
        )?;
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(|| NoiseSaltProgram(program));
    }

    Ok(renderer
        .egl_context()
        .user_data()
        .get::<NoiseSaltProgram>()
        .expect("noise salt shader should be initialized")
        .0
        .clone())
}

fn compile_directional_blur_program(
    renderer: &mut GlesRenderer,
) -> Result<GlesTexProgram, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<DirectionalBlurProgram>()
        .is_none()
    {
        use smithay::backend::renderer::gles::UniformType;
        let program = renderer.compile_custom_texture_shader(
            wrap_texture_stage_source(include_str!("directional_blur.frag")),
            &{
                let mut names = effect_context_uniform_names();
                names.push(UniformName::new("blur_step_uv", UniformType::_2f));
                names.push(UniformName::new("blur_taps", UniformType::_1f));
                names
            },
        )?;
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(|| DirectionalBlurProgram(program));
    }

    Ok(renderer
        .egl_context()
        .user_data()
        .get::<DirectionalBlurProgram>()
        .expect("directional blur shader should be initialized")
        .0
        .clone())
}

fn compile_opaque_finish_program(
    renderer: &mut GlesRenderer,
) -> Result<GlesTexProgram, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<OpaqueFinishProgram>()
        .is_none()
    {
        let program = renderer.compile_custom_texture_shader(
            wrap_texture_stage_source(
                r#"
vec4 shader_main(EffectContext effect) {
    vec4 color = texture2D(tex, effect.texture_uv);
    color.a = 1.0;
    return color;
}
"#,
            ),
            &effect_context_uniform_names(),
        )?;
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(|| OpaqueFinishProgram(program));
    }

    Ok(renderer
        .egl_context()
        .user_data()
        .get::<OpaqueFinishProgram>()
        .expect("opaque finish shader should be initialized")
        .0
        .clone())
}

// Same as compile_opaque_finish_program but keeps the texture's alpha.
// Used for effects whose pipeline intentionally produces transparent
// regions (e.g. layer-source masks).
fn compile_alpha_preserving_finish_program(
    renderer: &mut GlesRenderer,
) -> Result<GlesTexProgram, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<AlphaPreservingFinishProgram>()
        .is_none()
    {
        let program = renderer.compile_custom_texture_shader(
            wrap_texture_stage_source(
                r#"
vec4 shader_main(EffectContext effect) {
    return texture2D(tex, effect.texture_uv);
}
"#,
            ),
            &effect_context_uniform_names(),
        )?;
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(|| AlphaPreservingFinishProgram(program));
    }

    Ok(renderer
        .egl_context()
        .user_data()
        .get::<AlphaPreservingFinishProgram>()
        .expect("alpha preserving finish shader should be initialized")
        .0
        .clone())
}

fn blend_shader_programs(renderer: &mut GlesRenderer) -> Result<BlendPrograms, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<BlendProgramCache>()
        .is_none()
    {
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(BlendProgramCache::default);
    }

    if let Some(programs) = renderer
        .egl_context()
        .user_data()
        .get::<BlendProgramCache>()
        .expect("blend shader cache should be initialized")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return Ok(programs);
    }

    let renderer_context_id = renderer.context_id();
    let programs = renderer.with_context(|gl| unsafe {
        let program = link_program(
            gl,
            include_str!("backdrop_blur.vert"),
            include_str!("blend_raw.frag"),
        )?;
        let vert = c"vert";
        let tex = c"tex";
        let tex2 = c"tex2";
        let blend_mode = c"blend_mode";
        let blend_alpha = c"blend_alpha";

        Ok::<_, GlesError>(BlendPrograms {
            program: BlendProgramInternal {
                program,
                uniform_tex: gl.GetUniformLocation(program, tex.as_ptr()),
                uniform_tex2: gl.GetUniformLocation(program, tex2.as_ptr()),
                uniform_blend_mode: gl.GetUniformLocation(program, blend_mode.as_ptr()),
                uniform_blend_alpha: gl.GetUniformLocation(program, blend_alpha.as_ptr()),
                attrib_vert: gl.GetAttribLocation(program, vert.as_ptr()),
            },
            renderer_context_id,
        })
    })??;

    *renderer
        .egl_context()
        .user_data()
        .get::<BlendProgramCache>()
        .expect("blend shader cache should be initialized")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(programs.clone());

    Ok(programs)
}

fn compile_texture_stage_program(
    renderer: &mut GlesRenderer,
    stage: &ShaderStage,
) -> Result<GlesTexProgram, ShaderEffectError> {
    compile_texture_program(
        renderer,
        &stage.shader.path,
        "stage",
        false,
        Some(&stage.uniforms),
    )
}

fn wrap_multi_texture_stage_source(source: &str) -> String {
    format!(
        r#"#version 100

precision highp float;

uniform sampler2D tex;
uniform vec2 effect_texture_size_phy_px;
uniform vec4 effect_content_rect_phy_px;
uniform vec4 effect_frame_rect_phy_px;

varying vec2 v_coords;

{effect_context}

{source}

void main() {{
    EffectContext effect = make_effect_context(
        v_coords,
        effect_texture_size_phy_px,
        effect_content_rect_phy_px,
        effect_frame_rect_phy_px
    );
    gl_FragColor = shader_main(effect);
}}
"#,
        effect_context = effect_context_shader_prelude(),
    )
}

fn multi_texture_stage_program(
    renderer: &mut GlesRenderer,
    stage: &ShaderStage,
) -> Result<Arc<MultiTextureStageProgram>, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<MultiTextureStageProgramCache>()
        .is_none()
    {
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(MultiTextureStageProgramCache::default);
    }
    let mut cache_key = format!("effect-context-v1:multi-texture:{}", stage.shader.path);
    for name in stage.textures.keys() {
        cache_key.push_str(":texture:");
        cache_key.push_str(name);
    }
    for (name, value) in &stage.uniforms {
        let kind = value.shape_key();
        cache_key.push_str(":uniform:");
        cache_key.push_str(name);
        cache_key.push(':');
        cache_key.push_str(&kind);
    }
    if cached_shader_is_outdated(renderer, &cache_key, &stage.shader.path) {
        renderer
            .egl_context()
            .user_data()
            .get::<MultiTextureStageProgramCache>()
            .expect("multi texture stage cache should be initialized")
            .programs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&cache_key);
    }
    let retired_programs = renderer
        .egl_context()
        .user_data()
        .get::<MultiTextureStageProgramCache>()
        .expect("multi texture stage cache should be initialized")
        .retired_programs
        .clone();
    // A retry evicts a cached stand-in, but a caller may still hold an Arc to it.
    // Only the final drop queues deletion. Do not make the context current on
    // healthy cache hits, and leave the queue intact if context activation fails.
    let cleanup_pending = !retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty();
    if cleanup_pending {
        renderer.with_context(|gl| unsafe {
            delete_retired_multi_texture_programs(gl, &retired_programs);
        })?;
    }
    if let Some(program) = renderer
        .egl_context()
        .user_data()
        .get::<MultiTextureStageProgramCache>()
        .expect("multi texture stage cache should be initialized")
        .programs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&cache_key)
        .cloned()
    {
        return Ok(program);
    }

    let renderer_context_id = renderer.context_id();
    let program = compile_shader_or_fallback(
        renderer,
        &cache_key,
        &stage.shader.path,
        FALLBACK_TEXTURE_SHADER,
        wrap_multi_texture_stage_source,
        |renderer, source| {
            let wrapped = wrap_multi_texture_stage_source(source);
            let program = renderer.with_context(|gl| unsafe {
                let program = link_program(gl, include_str!("backdrop_blur.vert"), &wrapped)?;
                let location = |name: &str| {
                    CString::new(name)
                        .ok()
                        .map(|name| gl.GetUniformLocation(program, name.as_ptr()))
                        .unwrap_or(-1)
                };
                Ok::<_, GlesError>(Arc::new(MultiTextureStageProgram {
                    program,
                    uniform_tex: location("tex"),
                    uniform_texture_size: location("effect_texture_size_phy_px"),
                    uniform_content_rect: location("effect_content_rect_phy_px"),
                    uniform_frame_rect: location("effect_frame_rect_phy_px"),
                    uniform_frame_shape: [
                        location("effect_frame_radius_phy_px"),
                        location("effect_frame_border_phy_px"),
                        location("effect_clip_rect_phy_px"),
                        location("effect_clip_radius_phy_px"),
                    ],
                    uniform_has_clip: location("effect_has_clip"),
                    uniform_scale: location("effect_scale"),
                    texture_uniforms: stage
                        .textures
                        .keys()
                        .map(|name| (name.clone(), location(name)))
                        .collect(),
                    value_uniforms: stage
                        .uniforms
                        .iter()
                        .map(|(name, value)| {
                            let location_name = match value {
                                ShaderUniformValue::FloatArray(_)
                                | ShaderUniformValue::Vec2Array(_)
                                | ShaderUniformValue::Vec3Array(_)
                                | ShaderUniformValue::Vec4Array(_) => format!("{name}[0]"),
                                _ => name.clone(),
                            };
                            (name.clone(), location(&location_name))
                        })
                        .collect(),
                    attrib_vert: gl.GetAttribLocation(program, c"vert".as_ptr()),
                    renderer_context_id: renderer_context_id.clone(),
                    retired_programs: retired_programs.clone(),
                }))
            })??;
            Ok(program)
        },
    )?;
    renderer
        .egl_context()
        .user_data()
        .get::<MultiTextureStageProgramCache>()
        .expect("multi texture stage cache should be initialized")
        .programs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(cache_key, program.clone());
    Ok(program)
}

fn compile_texture_program(
    renderer: &mut GlesRenderer,
    path: &str,
    namespace: &str,
    with_clip: bool,
    uniforms: Option<&std::collections::BTreeMap<String, ShaderUniformValue>>,
) -> Result<GlesTexProgram, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<TextureStageProgramCache>()
        .is_none()
    {
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(TextureStageProgramCache::default);
    }

    let mut cache_key = format!("effect-context-v1:{namespace}:{path}:{with_clip}");
    if let Some(uniforms) = uniforms {
        for (name, value) in uniforms {
            let kind = value.shape_key();
            cache_key.push(':');
            cache_key.push_str(name);
            cache_key.push(':');
            cache_key.push_str(&kind);
        }
    }
    if cached_shader_is_outdated(renderer, &cache_key, path) {
        renderer
            .egl_context()
            .user_data()
            .get::<TextureStageProgramCache>()
            .expect("texture stage cache should be initialized")
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&cache_key);
    }
    if let Some(program) = renderer
        .egl_context()
        .user_data()
        .get::<TextureStageProgramCache>()
        .expect("texture stage cache should be initialized")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&cache_key)
        .cloned()
    {
        return Ok(program);
    }

    let wrap = move |source: &str| {
        if with_clip {
            wrap_backdrop_shader_source(source)
        } else {
            wrap_texture_stage_source(source)
        }
    };
    let mut uniform_names = if with_clip {
        vec![
            UniformName::new(
                "uv_offset",
                smithay::backend::renderer::gles::UniformType::_2f,
            ),
            UniformName::new(
                "uv_scale",
                smithay::backend::renderer::gles::UniformType::_2f,
            ),
            UniformName::new(
                "rect_size",
                smithay::backend::renderer::gles::UniformType::_2f,
            ),
            UniformName::new(
                "render_scale",
                smithay::backend::renderer::gles::UniformType::_1f,
            ),
            UniformName::new(
                "clip_enabled",
                smithay::backend::renderer::gles::UniformType::_1f,
            ),
            UniformName::new(
                "clip_rect",
                smithay::backend::renderer::gles::UniformType::_4f,
            ),
            UniformName::new(
                "clip_radius",
                smithay::backend::renderer::gles::UniformType::_4f,
            ),
        ]
    } else {
        effect_context_uniform_names()
    };
    if let Some(uniforms) = uniforms {
        for (name, value) in uniforms {
            append_shader_uniform_names(&mut uniform_names, name, value);
        }
    }
    let program = compile_shader_or_fallback(
        renderer,
        &cache_key,
        path,
        FALLBACK_TEXTURE_SHADER,
        wrap,
        |renderer, source| Ok(renderer.compile_custom_texture_shader(wrap(source), &uniform_names)?),
    )?;
    renderer
        .egl_context()
        .user_data()
        .get::<TextureStageProgramCache>()
        .expect("texture stage cache should be initialized")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(cache_key, program.clone());
    Ok(program)
}

fn blur_shader_programs(
    renderer: &mut GlesRenderer,
) -> Result<BlurShaderPrograms, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<BlurShaderProgramCache>()
        .is_none()
    {
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(BlurShaderProgramCache::default);
    }

    if let Some(programs) = renderer
        .egl_context()
        .user_data()
        .get::<BlurShaderProgramCache>()
        .expect("blur shader cache should be initialized")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return Ok(programs);
    }

    let renderer_context_id = renderer.context_id();
    let programs = renderer.with_context(|gl| unsafe {
        let down = compile_blur_program(gl, include_str!("backdrop_blur_down.frag"))?;
        let up = compile_blur_program(gl, include_str!("backdrop_blur_up.frag"))?;
        Ok::<_, GlesError>(BlurShaderPrograms {
            down,
            up,
            renderer_context_id,
        })
    })??;
    *renderer
        .egl_context()
        .user_data()
        .get::<BlurShaderProgramCache>()
        .expect("blur shader cache should be initialized")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(programs.clone());
    Ok(programs)
}

unsafe fn compile_blur_program(
    gl: &ffi::Gles2,
    src: &str,
) -> Result<BlurProgramInternal, GlesError> {
    let program = unsafe { link_program(gl, include_str!("backdrop_blur.vert"), src)? };

    let vert = c"vert";
    let tex = c"tex";
    let half_pixel = c"half_pixel";
    let offset = c"offset";

    Ok(BlurProgramInternal {
        program,
        uniform_tex: unsafe { gl.GetUniformLocation(program, tex.as_ptr()) },
        uniform_half_pixel: unsafe { gl.GetUniformLocation(program, half_pixel.as_ptr()) },
        uniform_offset: unsafe { gl.GetUniformLocation(program, offset.as_ptr()) },
        attrib_vert: unsafe { gl.GetAttribLocation(program, vert.as_ptr()) },
    })
}

fn wrap_pixel_shader_source(source: &str) -> String {
    format!(
        r#"
precision highp float;

uniform float alpha;
uniform vec2 size;
uniform float render_scale;
uniform float clip_enabled;
uniform vec4 clip_rect;
uniform vec4 clip_radius;

varying vec2 v_coords;

{effect_context}

float rounded_rect_alpha(vec2 coords, vec2 rect_size, vec4 radius) {{
    vec2 half_size = rect_size * 0.5;
    vec2 p = coords - half_size;
    float r;
    if (p.x >= 0.0) {{
        r = p.y >= 0.0 ? radius.z : radius.y;
    }} else {{
        r = p.y >= 0.0 ? radius.w : radius.x;
    }}
    vec2 q = abs(p) - (half_size - vec2(r));
    float dist = min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
    float half_px = 0.5 / max(render_scale, 1.0);
    return 1.0 - smoothstep(-half_px, half_px, dist);
}}

{source}

void main() {{
    vec2 coords = v_coords * size;
    EffectContext effect =
        make_effect_context(v_coords, size, vec4(0.0, 0.0, size), vec4(0.0, 0.0, size));
    vec4 color = shader_main(effect);
    color.a *= alpha;
    color.rgb *= color.a;
    if (clip_enabled > 0.5) {{
        vec2 clip_coords = coords - clip_rect.xy;
        color *= rounded_rect_alpha(clip_coords, clip_rect.zw, clip_radius);
    }}
    gl_FragColor = color;
}}
"#,
        effect_context = effect_context_shader_prelude(),
    )
}

fn wrap_backdrop_shader_source(source: &str) -> String {
    format!(
        r#"
//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

// Unconditional highp: with the GL_FRAGMENT_PRECISION_HIGH fallback the
// NVIDIA GLES driver ended up evaluating these shaders in fp16, whose ulp
// is 2 at coordinates ~2454 — uv * rect_size quantized to even pixels and
// produced visible seams at effect edges. Smithay's own texture.frag also
// declares highp unconditionally, so every supported driver accepts this.
precision highp float;

#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
uniform vec2 uv_offset;
uniform vec2 uv_scale;
uniform vec2 rect_size;
uniform float render_scale;
uniform float clip_enabled;
uniform vec4 clip_rect;
uniform vec4 clip_radius;

varying vec2 v_coords;

{effect_context}

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

float rounded_rect_alpha(vec2 coords, vec2 rect_size, vec4 radius) {{
    vec2 half_size = rect_size * 0.5;
    vec2 p = coords - half_size;
    float r;
    if (p.x >= 0.0) {{
        r = p.y >= 0.0 ? radius.z : radius.y;
    }} else {{
        r = p.y >= 0.0 ? radius.w : radius.x;
    }}
    vec2 q = abs(p) - (half_size - vec2(r));
    float dist = min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
    float half_px = 0.5 / max(render_scale, 1.0);
    return 1.0 - smoothstep(-half_px, half_px, dist);
}}

{source}

void main() {{
    EffectContext effect = make_effect_context(
        v_coords,
        rect_size,
        vec4(0.0, 0.0, rect_size),
        vec4(0.0, 0.0, rect_size)
    );
    vec4 color = shader_main(effect);
    color.a *= alpha;
    color.rgb *= color.a;

    if (clip_enabled > 0.5) {{
        // v_coords is smithay's texture varying: it spans the sampled src
        // subrect in normalized texture coordinates, not [0,1] across the
        // quad. When the pipeline output carries capture padding the src is
        // offset/shrunk, so the clip position must be reconstructed from the
        // quad-local uv ((v_coords - uv_offset) / uv_scale) — using raw
        // v_coords dilates the clip rect by the padding and the rounded
        // corners never clip anything.
        vec2 local_uv = v_coords;
        if (uv_scale.x > 0.0) local_uv.x = (local_uv.x - uv_offset.x) / uv_scale.x;
        if (uv_scale.y > 0.0) local_uv.y = (local_uv.y - uv_offset.y) / uv_scale.y;
        vec2 coords = local_uv * rect_size;
        vec2 clip_coords = coords - clip_rect.xy;
        color *= rounded_rect_alpha(clip_coords, clip_rect.zw, clip_radius);
    }}

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}}
"#,
        effect_context = effect_context_shader_prelude(),
    )
}

fn effect_context_shader_prelude() -> &'static str {
    r#"
// The shape of what the effect belongs to. Programs that do not know it
// leave these at zero (no radius, border or clip; scale 1).
uniform vec4 effect_frame_radius_phy_px;
uniform vec4 effect_frame_border_phy_px;
uniform vec4 effect_clip_rect_phy_px;
uniform vec4 effect_clip_radius_phy_px;
uniform float effect_has_clip;
uniform float effect_scale;

struct EffectContext {
    vec2 texture_uv;
    vec2 texture_size_phy_px;
    vec4 content_rect_phy_px;
    vec4 frame_rect_phy_px;
    vec4 frame_radius_phy_px;   // top-left, top-right, bottom-right, bottom-left
    vec4 frame_border_phy_px;   // top, right, bottom, left
    vec4 clip_rect_phy_px;      // in the texture, like frame_rect_phy_px
    vec4 clip_radius_phy_px;
    bool has_clip;
    float scale;                // physical pixels per logical pixel
    // Former names of the size/rect fields above (same values).
    vec2 texture_size_px;
    vec4 content_rect_px;
    vec4 frame_rect_px;
};

EffectContext make_effect_context(
    vec2 texture_uv,
    vec2 texture_size_phy_px,
    vec4 content_rect_phy_px,
    vec4 frame_rect_phy_px
) {
    return EffectContext(
        texture_uv,
        texture_size_phy_px,
        content_rect_phy_px,
        frame_rect_phy_px,
        effect_frame_radius_phy_px,
        effect_frame_border_phy_px,
        effect_clip_rect_phy_px,
        effect_clip_radius_phy_px,
        effect_has_clip > 0.5,
        effect_scale > 0.0 ? effect_scale : 1.0,
        texture_size_phy_px,
        content_rect_phy_px,
        frame_rect_phy_px
    );
}

// Signed distance to a rounded rect (negative inside). `rect` is
// (x, y, width, height); `radius` is top-left, top-right, bottom-right,
// bottom-left.
float shoji_rrect_sdf(vec2 p, vec4 rect, vec4 radius) {
    vec2 half_size = rect.zw * 0.5;
    vec2 q = p - rect.xy - half_size;
    float r;
    if (q.x >= 0.0) {
        r = q.y >= 0.0 ? radius.z : radius.y;
    } else {
        r = q.y >= 0.0 ? radius.w : radius.x;
    }
    r = min(r, min(half_size.x, half_size.y));
    vec2 d = abs(q) - (half_size - vec2(r));
    return min(max(d.x, d.y), 0.0) + length(max(d, 0.0)) - r;
}

// Pixel coverage of a signed distance, antialiased over one physical pixel.
float shoji_coverage(float sdf) {
    return clamp(0.5 - sdf, 0.0, 1.0);
}

vec2 effect_texture_phy_px(EffectContext effect) {
    return effect.texture_uv * effect.texture_size_phy_px;
}

vec2 effect_content_phy_px(EffectContext effect) {
    return effect_texture_phy_px(effect) - effect.content_rect_phy_px.xy;
}

vec2 effect_content_uv(EffectContext effect) {
    return effect_content_phy_px(effect) / max(effect.content_rect_phy_px.zw, vec2(1.0));
}

vec2 effect_texture_uv_from_content_phy_px(EffectContext effect, vec2 content_phy_px) {
    return (effect.content_rect_phy_px.xy + content_phy_px) /
        max(effect.texture_size_phy_px, vec2(1.0));
}

vec2 effect_frame_phy_px(EffectContext effect) {
    return effect_texture_phy_px(effect) - effect.frame_rect_phy_px.xy;
}

vec2 effect_frame_uv(EffectContext effect) {
    return effect_frame_phy_px(effect) / max(effect.frame_rect_phy_px.zw, vec2(1.0));
}

// Signed distance to the frame's rounded rect (negative inside).
float effect_frame_sdf(EffectContext effect) {
    return shoji_rrect_sdf(
        effect_texture_phy_px(effect),
        effect.frame_rect_phy_px,
        effect.frame_radius_phy_px
    );
}

float effect_frame_coverage(EffectContext effect) {
    return shoji_coverage(effect_frame_sdf(effect));
}

// Signed distance to the inner edge of the frame's border.
float effect_frame_inner_sdf(EffectContext effect) {
    vec4 b = effect.frame_border_phy_px;
    vec4 r = effect.frame_radius_phy_px;
    vec4 rect = effect.frame_rect_phy_px;
    vec4 inner = vec4(rect.xy + vec2(b.w, b.x), max(rect.zw - vec2(b.y + b.w, b.x + b.z), vec2(0.0)));
    vec4 inner_radius = max(r - vec4(max(b.x, b.w), max(b.x, b.y), max(b.z, b.y), max(b.z, b.w)), vec4(0.0));
    return shoji_rrect_sdf(effect_texture_phy_px(effect), inner, inner_radius);
}

// Signed distance to the clip ShojiWM applies (very negative without one).
float effect_clip_sdf(EffectContext effect) {
    if (!effect.has_clip) {
        return -1.0e6;
    }
    return shoji_rrect_sdf(
        effect_texture_phy_px(effect),
        effect.clip_rect_phy_px,
        effect.clip_radius_phy_px
    );
}

float effect_clip_coverage(EffectContext effect) {
    return shoji_coverage(effect_clip_sdf(effect));
}

// Former helper names.
vec2 effect_texture_px(EffectContext effect) {
    return effect_texture_phy_px(effect);
}

vec2 effect_content_px(EffectContext effect) {
    return effect_content_phy_px(effect);
}

vec2 effect_texture_uv_from_content_px(EffectContext effect, vec2 content_px) {
    return effect_texture_uv_from_content_phy_px(effect, content_px);
}

vec2 effect_frame_px(EffectContext effect) {
    return effect_frame_phy_px(effect);
}
"#
}

fn wrap_texture_stage_source(source: &str) -> String {
    format!(
        r#"
//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

// Unconditional highp — see wrap_backdrop_shader_source for the rationale
// (fp16 fallback quantized uv * rect_size to even pixels on NVIDIA).
precision highp float;

#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform vec2 effect_texture_size_phy_px;
uniform vec4 effect_content_rect_phy_px;
uniform vec4 effect_frame_rect_phy_px;

varying vec2 v_coords;

{effect_context}

{source}

void main() {{
    EffectContext effect = make_effect_context(
        v_coords,
        effect_texture_size_phy_px,
        effect_content_rect_phy_px,
        effect_frame_rect_phy_px
    );
    gl_FragColor = shader_main(effect);
}}
"#,
        effect_context = effect_context_shader_prelude(),
    )
}

fn uniforms_for_spec(spec: &ShaderEffectSpec) -> Vec<Uniform<'static>> {
    let clip_rect = spec
        .clip_rect
        .map(|rect| [rect.x, rect.y, rect.width, rect.height])
        .unwrap_or([0.0f32, 0.0f32, 0.0f32, 0.0f32]);
    let clip_radius = spec.clip_radius.max(0.0);
    let mut uniforms = vec![
        Uniform::new("render_scale", spec.render_scale.max(1.0)),
        Uniform::new(
            "clip_enabled",
            if spec.clip_rect.is_some() {
                1.0f32
            } else {
                0.0f32
            },
        ),
        Uniform::new("clip_rect", clip_rect),
        Uniform::new(
            "clip_radius",
            [clip_radius, clip_radius, clip_radius, clip_radius],
        ),
    ];
    // The pixel path works in the element's own coordinate space (its area),
    // so the frame is the whole area and pixel lengths shrink by the render
    // scale.
    let to_area = 1.0 / spec.render_scale.max(0.0001);
    let area = Rectangle::<i32, Buffer>::from_size((spec.rect.size.w, spec.rect.size.h).into());
    uniforms.extend(effect_context_uniforms(
        (spec.rect.size.w, spec.rect.size.h),
        area,
        ResolvedEffectFrame {
            rect: area,
            radius: spec.frame.radius.map(|value| value * to_area),
            border: spec.frame.border.map(|value| value * to_area),
            clip: spec.frame.clip.map(|clip| EffectFrameClip {
                rect: clip.rect.map(|value| value * to_area),
                radius: clip.radius.map(|value| value * to_area),
            }),
            scale: spec.frame.scale * to_area,
        },
    ));
    if let Some(stage) = spec.shader.last_shader_stage() {
        uniforms.extend(uniforms_for_shader_stage(stage));
    }
    uniforms
}

fn uniforms_for_shader_stage(stage: &ShaderStage) -> Vec<Uniform<'static>> {
    let mut uniforms = Vec::new();
    for (name, value) in &stage.uniforms {
        append_shader_uniform_values(&mut uniforms, name, value);
    }
    uniforms
}

pub fn backdrop_shader_element(
    renderer: &mut GlesRenderer,
    element_id: Id,
    commit_counter: CommitCounter,
    texture: GlesTexture,
    display_rect: Rectangle<i32, Logical>,
    sample_rect: Rectangle<i32, Logical>,
    captured_rect: Rectangle<i32, Logical>,
    _shader: &CompiledEffect,
    alpha: f32,
    render_scale: f32,
    clip_rect: Option<SnappedLogicalRect>,
    clip_radius: f32,
    debug_label: String,
) -> Result<StableBackdropTextureElement, ShaderEffectError> {
    backdrop_shader_element_with_geometry(
        renderer,
        element_id,
        commit_counter,
        texture,
        display_rect,
        crate::backend::visual::logical_rect_to_physical_rect(
            crate::ssd::LogicalRect::new(
                display_rect.loc.x,
                display_rect.loc.y,
                display_rect.size.w,
                display_rect.size.h,
            ),
            Point::from((0, 0)),
            Scale::from((render_scale as f64, render_scale as f64)),
        ),
        sample_rect,
        captured_rect,
        _shader,
        alpha,
        render_scale,
        [0.0, 0.0],
        clip_rect,
        clip_radius,
        debug_label,
    )
}

pub fn backdrop_shader_element_with_geometry(
    renderer: &mut GlesRenderer,
    element_id: Id,
    commit_counter: CommitCounter,
    texture: GlesTexture,
    display_rect: Rectangle<i32, Logical>,
    geometry: Rectangle<i32, Physical>,
    sample_rect: Rectangle<i32, Logical>,
    captured_rect: Rectangle<i32, Logical>,
    shader: &CompiledEffect,
    alpha: f32,
    render_scale: f32,
    sample_uv_phase: [f32; 2],
    clip_rect: Option<SnappedLogicalRect>,
    clip_radius: f32,
    debug_label: String,
) -> Result<StableBackdropTextureElement, ShaderEffectError> {
    let texture_size = texture.size();
    let captured_width_px = texture_size.w.max(1);
    let captured_height_px = texture_size.h.max(1);
    let logical_to_texture_px = |value: f64, logical_size: i32, texture_size: i32| -> i32 {
        if logical_size <= 0 {
            return 0;
        }
        (value * texture_size as f64 / logical_size as f64).round() as i32
    };
    let sample_left_px = logical_to_texture_px(
        (sample_rect.loc.x - captured_rect.loc.x) as f64,
        captured_rect.size.w,
        captured_width_px,
    )
    .clamp(0, captured_width_px);
    let sample_top_px = logical_to_texture_px(
        (sample_rect.loc.y - captured_rect.loc.y) as f64,
        captured_rect.size.h,
        captured_height_px,
    )
    .clamp(0, captured_height_px);
    let sample_right_px = logical_to_texture_px(
        (sample_rect.loc.x + sample_rect.size.w - captured_rect.loc.x) as f64,
        captured_rect.size.w,
        captured_width_px,
    )
    .clamp(0, captured_width_px);
    let sample_bottom_px = logical_to_texture_px(
        (sample_rect.loc.y + sample_rect.size.h - captured_rect.loc.y) as f64,
        captured_rect.size.h,
        captured_height_px,
    )
    .clamp(0, captured_height_px);
    let sample_width_px = (sample_right_px - sample_left_px).max(0);
    let sample_height_px = (sample_bottom_px - sample_top_px).max(0);
    let src = Rectangle::new(
        smithay::utils::Point::from((sample_left_px as f64, sample_top_px as f64)),
        (sample_width_px as f64, sample_height_px as f64).into(),
    );
    backdrop_shader_element_sampling(
        renderer,
        element_id,
        commit_counter,
        texture,
        display_rect,
        geometry,
        src,
        sample_uv_phase,
        shader,
        alpha,
        render_scale,
        clip_rect,
        clip_radius,
        debug_label,
    )
}

/// A backdrop element drawing `src`, in `texture`'s pixels, over `geometry`.
pub fn backdrop_shader_element_sampling(
    renderer: &mut GlesRenderer,
    element_id: Id,
    commit_counter: CommitCounter,
    texture: GlesTexture,
    display_rect: Rectangle<i32, Logical>,
    geometry: Rectangle<i32, Physical>,
    src: Rectangle<f64, Buffer>,
    sample_uv_phase: [f32; 2],
    shader: &CompiledEffect,
    alpha: f32,
    render_scale: f32,
    clip_rect: Option<SnappedLogicalRect>,
    clip_radius: f32,
    debug_label: String,
) -> Result<StableBackdropTextureElement, ShaderEffectError> {
    // Plain backdrop blur is fully opaque, so the default display program
    // forces alpha to 1.0 to hide capture/blur alpha noise at the edges (see
    // EffectAlphaMode). Effects that declare `alpha: "preserve"` keep the
    // pipeline's alpha intact, otherwise masked-out areas would show up as
    // opaque black. The mode is an explicit opt-in from the config, never
    // inferred from the pipeline contents.
    let program = match shader.alpha {
        crate::ssd::EffectAlphaMode::Preserve => {
            compile_display_texture_program_preserve_alpha(renderer)?
        }
        crate::ssd::EffectAlphaMode::Opaque => compile_display_texture_program(renderer)?,
    };
    let texture_size = texture.size();
    let (width_px, height_px) = (texture_size.w.max(1) as f32, texture_size.h.max(1) as f32);
    let uv_offset = [
        (src.loc.x as f32 + sample_uv_phase[0]) / width_px,
        (src.loc.y as f32 + sample_uv_phase[1]) / height_px,
    ];
    let uv_scale = [src.size.w as f32 / width_px, src.size.h as f32 / height_px];
    if crate::env_flag!("SHOJI_GAP_DEBUG") {
        tracing::info!(
            debug_label = %debug_label,
            texture_size = ?texture_size,
            display_rect = ?display_rect,
            geometry = ?geometry,
            src = ?src,
            uv_offset = ?uv_offset,
            uv_scale = ?uv_scale,
            sample_uv_phase = ?sample_uv_phase,
            render_scale,
            clip_rect = ?clip_rect,
            clip_radius = clip_radius.max(0.0),
            "gap debug backdrop texture element params"
        );
    }
    Ok(StableBackdropTextureElement {
        texture,
        program,
        id: element_id,
        commit_counter,
        area: display_rect,
        geometry,
        src,
        alpha: alpha.clamp(0.0, 1.0),
        render_scale,
        clip_rect,
        clip_radius: clip_radius.max(0.0),
        uv_offset,
        uv_scale,
        debug_label,
        kind: Kind::Unspecified,
    })
}

pub fn apply_effect_pipeline(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    xray_texture: Option<GlesTexture>,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
) -> Result<GlesTexture, ShaderEffectError> {
    apply_effect_pipeline_with_cache(
        renderer,
        texture,
        xray_texture,
        size,
        sample_region,
        output_size,
        effect,
        frame,
        None,
        BackdropFinishMode::Materialize,
    )
}

pub fn apply_effect_pipeline_cached_for_key(
    renderer: &mut GlesRenderer,
    cache_key: String,
    texture: GlesTexture,
    xray_texture: Option<GlesTexture>,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
) -> Result<GlesTexture, ShaderEffectError> {
    SHARED_EFFECT_PIPELINE_CACHES.with(|caches| {
        let mut caches = caches.borrow_mut();
        let cache = caches.pipeline(renderer, cache_key);
        apply_effect_pipeline_cached(
            renderer,
            texture,
            xray_texture,
            size,
            sample_region,
            output_size,
            effect,
            frame,
            cache,
        )
    })
}

fn apply_effect_pipeline_cached(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    xray_texture: Option<GlesTexture>,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
    cache: &mut EffectPipelineCache,
) -> Result<GlesTexture, ShaderEffectError> {
    apply_effect_pipeline_cached_with_finish_mode(
        renderer,
        texture,
        xray_texture,
        size,
        sample_region,
        output_size,
        effect,
        frame,
        cache,
        BackdropFinishMode::Materialize,
    )
}

fn apply_effect_pipeline_cached_with_finish_mode(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    xray_texture: Option<GlesTexture>,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
    cache: &mut EffectPipelineCache,
    finish_mode: BackdropFinishMode,
) -> Result<GlesTexture, ShaderEffectError> {
    apply_effect_pipeline_with_cache(
        renderer,
        texture,
        xray_texture,
        size,
        sample_region,
        output_size,
        effect,
        frame,
        Some(cache),
        finish_mode,
    )
}

pub(crate) fn apply_overlay_effect(
    renderer: &mut GlesRenderer,
    snapshot: Option<GlesTexture>,
    backdrop: Option<GlesTexture>,
    size: (i32, i32),
    scale: f64,
    effect: &CompiledEffect,
    cache: &mut EffectInstancePipelineCache,
) -> Result<GlesTexture, ShaderEffectError> {
    let mut named = HashMap::new();
    if let Some(snapshot) = snapshot {
        named.insert(super::overlay::SNAPSHOT_NAME.to_owned(), snapshot);
    }
    let backdrop = match backdrop {
        Some(texture) => texture,
        None => solid_white_texture(renderer)?,
    };
    let rect = Rectangle::from_size(size.into());
    let mut ctx = EffectExecutionContext {
        backdrop,
        xray_backdrop: None,
        layer_source: None,
        popup_source: None,
        size,
        state_base_size: size,
        content_rect: rect,
        frame: ResolvedEffectFrame::new(EffectFrame::plain(None, scale), rect),
        named,
        source_signatures: EffectSourceSignatures::default(),
    };
    let cache = cache.begin_frame(renderer);
    // Window effects intentionally degrade to their unprocessed input. An overlay must
    // reject instead: a failed transition must never freeze an unchanged screenshot.
    let old_depth = EFFECT_PIPELINE_DEPTH.with(|depth| depth.replace(1));
    let old_stand_in = STAND_IN_SHADER_USED.with(|used| used.replace(false));
    let result = run_effect_pipeline_inner(
        renderer,
        effect,
        &mut ctx,
        None,
        Some(size),
        Some(cache),
        BackdropFinishMode::Materialize,
    );
    let failed_shader = STAND_IN_SHADER_USED.with(|used| used.replace(old_stand_in));
    EFFECT_PIPELINE_DEPTH.with(|depth| depth.set(old_depth));
    if failed_shader {
        Err(ShaderEffectError::OverlayShaderFailed)
    } else {
        result
    }
}

fn apply_effect_pipeline_with_cache(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    xray_texture: Option<GlesTexture>,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
    cache: Option<&mut EffectPipelineCache>,
    finish_mode: BackdropFinishMode,
) -> Result<GlesTexture, ShaderEffectError> {
    timescope::scope!("effect pipeline");
    let content_rect = effect_content_rect(size, sample_region);
    let mut ctx = EffectExecutionContext {
        backdrop: texture,
        xray_backdrop: xray_texture,
        layer_source: None,
        popup_source: None,
        size,
        state_base_size: size,
        content_rect,
        frame: ResolvedEffectFrame::new(frame, content_rect),
        named: HashMap::new(),
        source_signatures: EffectSourceSignatures::default(),
    };
    with_gpu_timing_renderer_span(renderer, "effect-pipeline-total", size, |renderer| {
        run_effect_pipeline(
            renderer,
            effect,
            &mut ctx,
            sample_region,
            output_size,
            cache,
            finish_mode,
        )
    })
}

/// Variant for the capture-based `replace` / `inFront` / `behindRootSurface`
/// slots: the captured subject (window, layer, or popup) is the pipeline
/// input, so it is exposed through every subject alias. Only the alias
/// matching the slot's input kind is required by the slot gate; the others
/// are populated so `layerSource()` / `popupSource()` also resolve as extra
/// shader textures inside these slots.
pub fn apply_effect_pipeline_cached_for_key_with_captured_subject(
    renderer: &mut GlesRenderer,
    cache_key: String,
    subject: GlesTexture,
    // Content signature of the captured subject, for `renderToIfDirty()`; `None` = unknown.
    subject_signature: Option<u64>,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    // The frame (e.g. the whole window) and its shape.
    frame: EffectFrame,
) -> Result<GlesTexture, ShaderEffectError> {
    SHARED_EFFECT_PIPELINE_CACHES.with(|caches| {
        let mut caches = caches.borrow_mut();
        let cache = caches.pipeline(renderer, cache_key);
        timescope::scope!("effect pipeline");
        let content_rect = effect_content_rect(size, sample_region);
        let mut ctx = EffectExecutionContext {
            backdrop: subject.clone(),
            xray_backdrop: None,
            layer_source: Some(subject.clone()),
            popup_source: Some(subject),
            size,
            state_base_size: size,
            content_rect,
            frame: ResolvedEffectFrame::new(frame, content_rect),
            named: HashMap::new(),
            // The captured subject feeds every subject alias, so its signature does too.
            source_signatures: EffectSourceSignatures {
                window: subject_signature,
                layer: subject_signature,
                popup: subject_signature,
            },
        };
        with_gpu_timing_renderer_span(renderer, "effect-pipeline-total", size, |renderer| {
            run_effect_pipeline(
                renderer,
                effect,
                &mut ctx,
                sample_region,
                output_size,
                Some(cache),
                BackdropFinishMode::Materialize,
            )
        })
    })
}

pub fn apply_effect_pipeline_cached_for_key_with_layer_source(
    renderer: &mut GlesRenderer,
    cache_key: String,
    texture: GlesTexture,
    xray_texture: Option<GlesTexture>,
    layer_source: GlesTexture,
    // Content signature of the captured layer, for `renderToIfDirty()`; `None` = unknown.
    layer_source_signature: Option<u64>,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
) -> Result<GlesTexture, ShaderEffectError> {
    SHARED_EFFECT_PIPELINE_CACHES.with(|caches| {
        let mut caches = caches.borrow_mut();
        let cache = caches.pipeline(renderer, cache_key);
        let mut ctx = EffectExecutionContext {
            backdrop: texture,
            xray_backdrop: xray_texture,
            layer_source: Some(layer_source),
            popup_source: None,
            size,
            state_base_size: size,
            content_rect: effect_content_rect(size, sample_region),
            frame: ResolvedEffectFrame::new(frame, effect_content_rect(size, sample_region)),
            named: HashMap::new(),
            source_signatures: EffectSourceSignatures {
                layer: layer_source_signature,
                ..Default::default()
            },
        };
        run_effect_pipeline(
            renderer,
            effect,
            &mut ctx,
            sample_region,
            output_size,
            Some(cache),
            BackdropFinishMode::Materialize,
        )
    })
}

pub fn apply_effect_pipeline_cached_for_key_with_popup_source(
    renderer: &mut GlesRenderer,
    cache_key: String,
    texture: GlesTexture,
    xray_texture: Option<GlesTexture>,
    popup_source: GlesTexture,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
) -> Result<GlesTexture, ShaderEffectError> {
    SHARED_EFFECT_PIPELINE_CACHES.with(|caches| {
        let mut caches = caches.borrow_mut();
        let cache = caches.pipeline(renderer, cache_key);
        apply_effect_pipeline_cached_with_popup_source_and_finish_mode(
            renderer,
            texture,
            xray_texture,
            popup_source,
            size,
            sample_region,
            output_size,
            effect,
            frame,
            cache,
            BackdropFinishMode::Materialize,
        )
    })
}

fn apply_effect_pipeline_cached_with_layer_source_and_finish_mode(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    layer_source: GlesTexture,
    layer_source_signature: u64,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
    cache: &mut EffectPipelineCache,
    finish_mode: BackdropFinishMode,
) -> Result<GlesTexture, ShaderEffectError> {
    let content_rect = effect_content_rect(size, sample_region);
    let mut ctx = EffectExecutionContext {
        backdrop: texture,
        xray_backdrop: None,
        layer_source: Some(layer_source),
        popup_source: None,
        size,
        state_base_size: size,
        content_rect,
        frame: ResolvedEffectFrame::new(frame, content_rect),
        named: HashMap::new(),
        source_signatures: EffectSourceSignatures {
            layer: Some(layer_source_signature),
            ..Default::default()
        },
    };
    run_effect_pipeline(
        renderer,
        effect,
        &mut ctx,
        sample_region,
        output_size,
        Some(cache),
        finish_mode,
    )
}

fn apply_effect_pipeline_cached_with_popup_source_and_finish_mode(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    xray_texture: Option<GlesTexture>,
    popup_source: GlesTexture,
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    effect: &CompiledEffect,
    frame: EffectFrame,
    cache: &mut EffectPipelineCache,
    finish_mode: BackdropFinishMode,
) -> Result<GlesTexture, ShaderEffectError> {
    let mut ctx = EffectExecutionContext {
        backdrop: texture,
        xray_backdrop: xray_texture,
        layer_source: None,
        popup_source: Some(popup_source),
        size,
        state_base_size: size,
        content_rect: effect_content_rect(size, sample_region),
        frame: ResolvedEffectFrame::new(frame, effect_content_rect(size, sample_region)),
        named: HashMap::new(),
        source_signatures: EffectSourceSignatures::default(),
    };
    run_effect_pipeline(
        renderer,
        effect,
        &mut ctx,
        sample_region,
        output_size,
        Some(cache),
        finish_mode,
    )
}

pub fn log_gap_texture_region_readback(
    renderer: &mut GlesRenderer,
    texture: &GlesTexture,
    src_region: Option<Rectangle<f64, Buffer>>,
    output_size: (i32, i32),
    subject: &str,
    label: &str,
    output_name: &str,
    window_id: &str,
) {
    if output_size.0 <= 0 || output_size.1 <= 0 {
        return;
    }

    let Ok(mut target) =
        Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, output_size.into())
    else {
        return;
    };
    let element = TextureRenderElement::from_static_texture(
        Id::new(),
        renderer.context_id(),
        Point::<f64, Physical>::from((0.0, 0.0)),
        texture.clone(),
        1,
        Transform::Normal,
        Some(1.0),
        src_region.map(|region| {
            Rectangle::new(
                Point::from((region.loc.x, region.loc.y)),
                (region.size.w, region.size.h).into(),
            )
        }),
        Some(output_size.into()),
        None,
        Kind::Unspecified,
    );
    let Ok(mut framebuffer) = renderer.bind(&mut target) else {
        return;
    };
    let mut damage_tracker = OutputDamageTracker::new(output_size, 1.0, Transform::Normal);
    let Ok(_) = damage_tracker.render_output(
        renderer,
        &mut framebuffer,
        0,
        &[element],
        [0.0, 0.0, 0.0, 0.0],
    ) else {
        return;
    };

    let output_rect = Rectangle::from_size(Size::<i32, Buffer>::from(output_size));
    let Ok(mapping) = renderer.copy_framebuffer(&framebuffer, output_rect, Fourcc::Abgr8888) else {
        return;
    };
    let Ok(bytes) = renderer.map_texture(&mapping) else {
        return;
    };
    drop(framebuffer);

    let width = output_size.0 as usize;
    let height = output_size.1 as usize;
    if width == 0 || height == 0 {
        return;
    }

    let mut left_gap_px = 0usize;
    while left_gap_px < width && column_is_fully_transparent(bytes, width, height, left_gap_px) {
        left_gap_px += 1;
    }

    let mut right_gap_px = 0usize;
    while right_gap_px < width
        && column_is_fully_transparent(bytes, width, height, width - 1 - right_gap_px)
    {
        right_gap_px += 1;
    }

    let mut top_gap_px = 0usize;
    while top_gap_px < height && row_is_fully_transparent(bytes, width, top_gap_px) {
        top_gap_px += 1;
    }

    let mut bottom_gap_px = 0usize;
    while bottom_gap_px < height
        && row_is_fully_transparent(bytes, width, height - 1 - bottom_gap_px)
    {
        bottom_gap_px += 1;
    }

    let nonzero_bounds = first_last_nonzero_alpha(bytes, width, height);
    let first_nonzero = nonzero_bounds.map(|(x, y, _, _)| (x as i32, y as i32));
    let last_nonzero = nonzero_bounds.map(|(_, _, x, y)| (x as i32, y as i32));
    let left_columns = summarize_edge_columns(bytes, width, height, false);
    let right_columns = summarize_edge_columns(bytes, width, height, true);
    let top_rows = summarize_edge_rows(bytes, width, height, false);
    let bottom_rows = summarize_edge_rows(bytes, width, height, true);

    tracing::info!(
        output = output_name,
        window_id,
        subject,
        label,
        src_region = ?src_region,
        output_size = ?output_size,
        first_nonzero = ?first_nonzero,
        last_nonzero = ?last_nonzero,
        left_gap_px,
        right_gap_px,
        top_gap_px,
        bottom_gap_px,
        left_columns = ?left_columns,
        right_columns = ?right_columns,
        top_rows = ?top_rows,
        bottom_rows = ?bottom_rows,
        "gap readback shader texture summary"
    );
}

pub fn invalidation_sample_rect(
    effect: &CompiledEffect,
    visible_rect: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    invalidation_sample_rect_for_policy(&effect.invalidate, visible_rect)
}

pub fn source_damage_intersects_rect(
    effect: &CompiledEffect,
    visible_rect: Rectangle<i32, Logical>,
    source_damage: &[crate::state::OwnedDamageRect],
) -> bool {
    source_damage_intersects_policy(&effect.invalidate, visible_rect, source_damage)
}

fn invalidation_sample_rect_for_policy(
    policy: &EffectInvalidationPolicy,
    visible_rect: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    match policy {
        EffectInvalidationPolicy::OnSourceDamageBox { damage_padding } => {
            let margin = (*damage_padding).max(0);
            Rectangle::new(
                Point::from((visible_rect.loc.x - margin, visible_rect.loc.y - margin)),
                (
                    visible_rect.size.w.saturating_add(margin.saturating_mul(2)),
                    visible_rect.size.h.saturating_add(margin.saturating_mul(2)),
                )
                    .into(),
            )
        }
        EffectInvalidationPolicy::Always => visible_rect,
        EffectInvalidationPolicy::Manual { base, .. } => base
            .as_deref()
            .map(|policy| invalidation_sample_rect_for_policy(policy, visible_rect))
            .unwrap_or(visible_rect),
    }
}

fn column_is_fully_transparent(bytes: &[u8], width: usize, height: usize, x: usize) -> bool {
    (0..height).all(|y| alpha_at(bytes, width, x, y) == 0)
}

fn row_is_fully_transparent(bytes: &[u8], width: usize, y: usize) -> bool {
    (0..width).all(|x| alpha_at(bytes, width, x, y) == 0)
}

fn alpha_at(bytes: &[u8], width: usize, x: usize, y: usize) -> u8 {
    let idx = (y * width + x) * 4 + 3;
    bytes.get(idx).copied().unwrap_or(0)
}

fn first_last_nonzero_alpha(
    bytes: &[u8],
    width: usize,
    height: usize,
) -> Option<(usize, usize, usize, usize)> {
    let mut first = None;
    let mut last = None;
    for y in 0..height {
        for x in 0..width {
            if alpha_at(bytes, width, x, y) != 0 {
                first.get_or_insert((x, y));
                last = Some((x, y));
            }
        }
    }
    first.zip(last).map(|((fx, fy), (lx, ly))| (fx, fy, lx, ly))
}

fn summarize_edge_columns(
    bytes: &[u8],
    width: usize,
    height: usize,
    from_right: bool,
) -> Vec<String> {
    let sample_count = width.min(4);
    (0..sample_count)
        .map(|offset| {
            let x = if from_right {
                width - 1 - offset
            } else {
                offset
            };
            summarize_column(bytes, width, height, x, offset)
        })
        .collect()
}

fn summarize_edge_rows(
    bytes: &[u8],
    width: usize,
    height: usize,
    from_bottom: bool,
) -> Vec<String> {
    let sample_count = height.min(4);
    (0..sample_count)
        .map(|offset| {
            let y = if from_bottom {
                height - 1 - offset
            } else {
                offset
            };
            summarize_row(bytes, width, y, offset)
        })
        .collect()
}

fn summarize_column(bytes: &[u8], width: usize, height: usize, x: usize, offset: usize) -> String {
    let mut transparent = 0usize;
    let mut min_alpha = u8::MAX;
    let mut max_alpha = 0u8;
    for y in 0..height {
        let alpha = alpha_at(bytes, width, x, y);
        if alpha == 0 {
            transparent += 1;
        }
        min_alpha = min_alpha.min(alpha);
        max_alpha = max_alpha.max(alpha);
    }
    format!(
        "offset={offset},x={x},transparent={transparent}/{height},min_alpha={min_alpha},max_alpha={max_alpha}"
    )
}

fn summarize_row(bytes: &[u8], width: usize, y: usize, offset: usize) -> String {
    let mut transparent = 0usize;
    let mut min_alpha = u8::MAX;
    let mut max_alpha = 0u8;
    for x in 0..width {
        let alpha = alpha_at(bytes, width, x, y);
        if alpha == 0 {
            transparent += 1;
        }
        min_alpha = min_alpha.min(alpha);
        max_alpha = max_alpha.max(alpha);
    }
    format!(
        "offset={offset},y={y},transparent={transparent}/{width},min_alpha={min_alpha},max_alpha={max_alpha}"
    )
}

fn source_damage_intersects_policy(
    policy: &EffectInvalidationPolicy,
    visible_rect: Rectangle<i32, Logical>,
    source_damage: &[crate::state::OwnedDamageRect],
) -> bool {
    match policy {
        EffectInvalidationPolicy::Always => true,
        EffectInvalidationPolicy::OnSourceDamageBox { .. } => {
            let sample_rect = invalidation_sample_rect_for_policy(policy, visible_rect);
            source_damage.iter().any(|damage| {
                let sample_right = sample_rect.loc.x.saturating_add(sample_rect.size.w);
                let sample_bottom = sample_rect.loc.y.saturating_add(sample_rect.size.h);
                let damage_right = damage.rect.x.saturating_add(damage.rect.width);
                let damage_bottom = damage.rect.y.saturating_add(damage.rect.height);
                let left = sample_rect.loc.x.max(damage.rect.x);
                let top = sample_rect.loc.y.max(damage.rect.y);
                let right = sample_right.min(damage_right);
                let bottom = sample_bottom.min(damage_bottom);
                right > left && bottom > top
            })
        }
        EffectInvalidationPolicy::Manual { dirty_when, base } => {
            *dirty_when
                || base.as_deref().is_some_and(|policy| {
                    source_damage_intersects_policy(policy, visible_rect, source_damage)
                })
        }
    }
}

/// `SHOJI_GPU_TIMING_DEBUG`: once a second, how many `renderToIfDirty()` side pipelines ran and
/// how many were skipped.
fn record_render_to_if_dirty(ran: bool) {
    if !gpu_timing_debug_enabled() {
        return;
    }
    static STATE: OnceLock<Mutex<(u64, u64, Instant)>> = OnceLock::new();
    let state = STATE.get_or_init(|| Mutex::new((0, 0, Instant::now())));
    let Ok(mut state) = state.lock() else {
        return;
    };
    if ran {
        state.0 += 1;
    } else {
        state.1 += 1;
    }
    if state.2.elapsed() >= GPU_TIMING_REPORT_INTERVAL {
        info!(
            ran = state.0,
            skipped = state.1,
            "renderToIfDirty aggregate"
        );
        *state = (0, 0, Instant::now());
    }
}

/// Runs a pipeline, and never lets a config-caused failure inside it propagate (see the note
/// above `take_pending_effect_errors`). When the pipeline failed, or ran with a stand-in for a
/// shader that does not compile, its result is not shown: an identity stage in the middle of a
/// pipeline exposes whatever intermediate it happened to receive (a mask, a distance field —
/// typically a large black box). The whole effect degrades to "its input, cropped like the real
/// output" instead, which for a backdrop effect looks exactly like having no effect at all.
fn run_effect_pipeline(
    renderer: &mut GlesRenderer,
    effect: &CompiledEffect,
    ctx: &mut EffectExecutionContext,
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    mut cache: Option<&mut EffectPipelineCache>,
    finish_mode: BackdropFinishMode,
) -> Result<GlesTexture, ShaderEffectError> {
    let depth = EFFECT_PIPELINE_DEPTH.with(|depth| {
        depth.set(depth.get() + 1);
        depth.get()
    });
    if depth == 1 {
        STAND_IN_SHADER_USED.with(|used| used.set(false));
        DEFERRED_UPSAMPLE.with(|slot| slot.set(None));
    }
    let result = run_effect_pipeline_inner(
        renderer,
        effect,
        ctx,
        sample_region,
        output_size,
        cache.as_deref_mut(),
        finish_mode,
    );
    EFFECT_PIPELINE_DEPTH.with(|depth| depth.set(depth.get() - 1));
    if depth > 1 {
        // A sub-pipeline: let the outermost level decide what to show.
        return result;
    }
    let degraded = match &result {
        Ok(_) => STAND_IN_SHADER_USED.with(Cell::get),
        Err(error) => {
            report_effect_error(format!(
                "effect pipeline failed: {error}\nThe effect is disabled until the config is fixed."
            ));
            true
        }
    };
    if !degraded {
        return result;
    }
    DEFERRED_UPSAMPLE.with(|slot| slot.set(None));
    let unprocessed = CompiledEffect {
        pipeline: Vec::new(),
        ..effect.clone()
    };
    EFFECT_PIPELINE_DEPTH.with(|depth| depth.set(depth.get() + 1));
    let fallback = run_effect_pipeline_inner(
        renderer,
        &unprocessed,
        ctx,
        sample_region,
        output_size,
        cache,
        finish_mode,
    );
    EFFECT_PIPELINE_DEPTH.with(|depth| depth.set(depth.get() - 1));
    Ok(fallback.unwrap_or_else(|_| ctx.backdrop.clone()))
}

fn run_effect_pipeline_inner(
    renderer: &mut GlesRenderer,
    effect: &CompiledEffect,
    ctx: &mut EffectExecutionContext,
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
    mut cache: Option<&mut EffectPipelineCache>,
    finish_mode: BackdropFinishMode,
) -> Result<GlesTexture, ShaderEffectError> {
    timescope::scope!("effect pipeline stages");
    let requested_output_size = requested_effect_output_size(sample_region, output_size);
    let input_uses_requested_size = effect_input_renders_directly_to_requested_size(&effect.input);
    let initial_input_size = if input_uses_requested_size {
        requested_output_size.unwrap_or(ctx.size)
    } else {
        ctx.size
    };
    let mut current = resolve_effect_input(
        renderer,
        &effect.input,
        ctx,
        initial_input_size,
        cache.as_deref_mut(),
    )?;
    let current_size = initial_input_size;
    let final_sample_region = if input_uses_requested_size {
        None
    } else {
        sample_region
    };

    if crate::env_flag!("SHOJI_GAP_DEBUG") {
        tracing::info!(
            effect_input = ?effect.input,
            ctx_size = ?ctx.size,
            requested_output_size = ?requested_output_size,
            initial_input_size = ?initial_input_size,
            input_uses_requested_size,
            final_sample_region = ?final_sample_region,
            "gap debug shader effect pipeline sizing"
        );
    }

    // Rate-limit per input size so cheap always-running pipelines (layer
    // bars) do not starve the rarely-invalidated window pipelines out of the
    // dump budget.
    let stage_readback = crate::env_flag!("SHOJI_GAP_STAGE_READBACK") && {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        static LAST_DUMP: Mutex<Option<HashMap<(i32, i32), Instant>>> = Mutex::new(None);
        let mut guard = LAST_DUMP.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let map = guard.get_or_insert_with(HashMap::new);
        let now = Instant::now();
        match map.get(&initial_input_size) {
            Some(last) if now.duration_since(*last) < Duration::from_secs(2) => false,
            _ => {
                map.insert(initial_input_size, now);
                true
            }
        }
    };
    if stage_readback {
        gap_stage_readback(renderer, "pipeline-input", &current);
    }

    for (index, stage) in effect.pipeline.iter().enumerate() {
        let stage_label = match stage {
            EffectStage::Noise(_) => "noise",
            EffectStage::DualKawaseBlur(_) => "blur",
            EffectStage::DirectionalBlur(_) => "directional-blur",
            EffectStage::Shader(_) => "shader",
            EffectStage::Save(_) => "save",
            EffectStage::Blend { .. } => "blend",
            EffectStage::Unit(_) => "unit",
            EffectStage::RenderTo { .. } => "render-to",
        };
        current = match stage {
            EffectStage::Noise(noise) => apply_noise_stage(
                renderer,
                current,
                current_size,
                ctx.content_rect,
                ctx.frame,
                noise.clone(),
                cache.as_deref_mut(),
            )?,
            EffectStage::DualKawaseBlur(blur) => {
                let pyramid = cache.as_deref_mut().map(EffectPipelineCache::blur_pyramid);
                // Only the display draw of a framebuffer backdrop knows to finish the blur.
                let defer = finish_mode == BackdropFinishMode::DeferToDisplay
                    && index + 1 == effect.pipeline.len()
                    && EFFECT_PIPELINE_DEPTH.with(Cell::get) == 1;
                let (blurred, deferred) = preblur_backdrop_texture(
                    renderer,
                    current,
                    current_size,
                    blur.radius,
                    blur.passes,
                    pyramid,
                    defer,
                )?;
                if deferred.is_some() {
                    DEFERRED_UPSAMPLE.with(|slot| slot.set(deferred));
                }
                blurred
            }
            EffectStage::DirectionalBlur(blur) => apply_directional_blur_stage(
                renderer,
                current,
                current_size,
                ctx.content_rect,
                ctx.frame,
                *blur,
                cache.as_deref_mut(),
            )?,
            EffectStage::Shader(shader) => apply_texture_shader_stage(
                renderer,
                current,
                current_size,
                shader,
                ctx,
                cache.as_deref_mut(),
            )?,
            EffectStage::Save(name) => {
                ctx.named.insert(name.clone(), current.clone());
                current
            }
            EffectStage::Blend { input, mode, alpha } => {
                let other =
                    resolve_effect_input(renderer, input, ctx, current_size, cache.as_deref_mut())?;
                apply_blend_stage(
                    renderer,
                    current,
                    other,
                    current_size,
                    *mode,
                    *alpha,
                    cache.as_deref_mut(),
                )?
            }
            EffectStage::Unit(effect) => {
                let _ = run_effect_pipeline(
                    renderer,
                    effect,
                    ctx,
                    final_sample_region,
                    output_size,
                    cache.as_deref_mut(),
                    BackdropFinishMode::Materialize,
                )?;
                current
            }
            EffectStage::RenderTo {
                target,
                effect,
                depends_on,
            } => {
                let state_size = effect_state_size(ctx.state_base_size, target.scale);
                // `renderToIfDirty()`: skip the whole side pipeline while nothing it declared a
                // dependency on has changed since the state was last written.
                let dirty_key = depends_on
                    .as_deref()
                    .filter(|_| !render_to_if_dirty_forced())
                    .and_then(|dependencies| {
                        render_to_dirty_key(
                            dependencies,
                            &ctx.source_signatures,
                            effect,
                            state_size,
                        )
                    });
                if let Some(dirty_key) = dirty_key
                    && !cache
                        .as_deref_mut()
                        .ok_or(ShaderEffectError::StateRequiresCache)?
                        .state_is_dirty(renderer, target, ctx.state_base_size, dirty_key)?
                {
                    record_render_to_if_dirty(false);
                    continue;
                }
                if depends_on.is_some() {
                    record_render_to_if_dirty(true);
                }
                let target_format = effect_state_fourcc(target.format);
                let previous_target_format = cache
                    .as_deref_mut()
                    .ok_or(ShaderEffectError::StateRequiresCache)?
                    .target_format
                    .replace(target_format);
                let previous_size = ctx.size;
                let previous_content_rect = ctx.content_rect;
                let previous_frame = ctx.frame;
                ctx.frame = ctx.frame.scaled(ctx.size, state_size);
                ctx.size = state_size;
                ctx.content_rect = Rectangle::from_size(state_size.into());
                let rendered = run_effect_pipeline(
                    renderer,
                    effect,
                    ctx,
                    None,
                    Some(state_size),
                    cache.as_deref_mut(),
                    BackdropFinishMode::Materialize,
                );
                cache
                    .as_deref_mut()
                    .expect("state cache was checked")
                    .target_format = previous_target_format;
                ctx.size = previous_size;
                ctx.content_rect = previous_content_rect;
                ctx.frame = previous_frame;
                let rendered = rendered?;
                let state_cache = cache
                    .as_deref_mut()
                    .ok_or(ShaderEffectError::StateRequiresCache)?;
                match dirty_key {
                    Some(dirty_key) => state_cache.adopt_state(
                        renderer,
                        target,
                        ctx.state_base_size,
                        &rendered,
                        dirty_key,
                    )?,
                    None => state_cache.commit_state(
                        renderer,
                        target,
                        ctx.state_base_size,
                        &rendered,
                    )?,
                }
                current
            }
        };
        if stage_readback {
            gap_stage_readback(renderer, stage_label, &current);
        }
    }

    if effect.is_backdrop() && finish_mode == BackdropFinishMode::Materialize {
        // The opaque finish hides capture/blur alpha noise for plain backdrop
        // blurs (see EffectAlphaMode for the full rationale). Effects that
        // declare `alpha: "preserve"` intentionally produce transparency
        // (e.g. layer-source masks) — forcing alpha to 1.0 there would turn
        // masked-out areas into opaque black. The mode is an explicit opt-in
        // from the config, never inferred from the pipeline contents.
        let program = match effect.alpha {
            crate::ssd::EffectAlphaMode::Preserve => {
                compile_alpha_preserving_finish_program(renderer)?
            }
            crate::ssd::EffectAlphaMode::Opaque => compile_opaque_finish_program(renderer)?,
        };
        if let Some(region) = final_sample_region {
            let target_size =
                output_size.unwrap_or((region.size.w.round() as i32, region.size.h.round() as i32));
            current = apply_texture_program_region(
                renderer,
                current,
                target_size,
                Some(region),
                program,
                effect_context_uniforms(
                    current_size,
                    effect_content_rect(current_size, Some(region)),
                    ctx.frame,
                ),
                cache.as_deref_mut(),
                "effect-crop-finish",
            )?;
        } else {
            current = apply_texture_program(
                renderer,
                current,
                current_size,
                program,
                effect_context_uniforms(current_size, ctx.content_rect, ctx.frame),
                cache,
                "effect-finish",
            )?;
        }
        if stage_readback {
            gap_stage_readback(renderer, "finish", &current);
        }
    }

    Ok(current)
}

fn resolve_effect_input(
    renderer: &mut GlesRenderer,
    input: &EffectInput,
    ctx: &mut EffectExecutionContext,
    requested_size: (i32, i32),
    mut cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    if let EffectInput::State(state) = input {
        return cache
            .ok_or(ShaderEffectError::StateRequiresCache)?
            .state_texture(renderer, state, ctx.state_base_size);
    }
    let texture = match input {
        EffectInput::Backdrop | EffectInput::WindowSource(_) => Ok(ctx.backdrop.clone()),
        EffectInput::LayerSource(_) => {
            ctx.layer_source
                .clone()
                .ok_or(ShaderEffectError::UnavailableInput {
                    input: "layerSource",
                })
        }
        EffectInput::PopupSource(_) => {
            ctx.popup_source
                .clone()
                .ok_or(ShaderEffectError::UnavailableInput {
                    input: "popupSource",
                })
        }
        EffectInput::XrayBackdrop => {
            ctx.xray_backdrop
                .clone()
                .ok_or(ShaderEffectError::UnavailableInput {
                    input: "xrayBackdropSource",
                })
        }
        EffectInput::Shader(stage) if !stage.textures.is_empty() => {
            let texture = solid_white_texture(renderer)?;
            apply_texture_shader_stage(
                renderer,
                texture,
                requested_size,
                stage,
                ctx,
                cache.as_deref_mut(),
            )
        }
        EffectInput::Shader(stage) => apply_shader_input_stage(
            renderer,
            requested_size,
            stage,
            ctx.frame,
            cache.as_deref_mut(),
        ),
        EffectInput::Named(name) => ctx
            .named
            .get(name)
            .cloned()
            .ok_or_else(|| ShaderEffectError::MissingNamedTexture { name: name.clone() }),
        EffectInput::State(_) => unreachable!("state inputs return above"),
        EffectInput::Image(path) => load_image_texture(renderer, path, requested_size),
    }?;
    align_effect_input_texture(renderer, texture, requested_size, ctx.content_rect, cache)
}

/// Maps a rect in a `from`-sized working texture into a `to`-sized one covering the same area.
fn scale_effect_rect(
    rect: Rectangle<i32, Buffer>,
    from: (i32, i32),
    to: (i32, i32),
) -> Rectangle<i32, Buffer> {
    let sx = to.0 as f64 / from.0.max(1) as f64;
    let sy = to.1 as f64 / from.1.max(1) as f64;
    Rectangle::new(
        Point::from((
            (rect.loc.x as f64 * sx).round() as i32,
            (rect.loc.y as f64 * sy).round() as i32,
        )),
        (
            (rect.size.w as f64 * sx).round().max(1.0) as i32,
            (rect.size.h as f64 * sy).round().max(1.0) as i32,
        )
            .into(),
    )
}

fn effect_content_rect(
    size: (i32, i32),
    sample_region: Option<Rectangle<f64, Buffer>>,
) -> Rectangle<i32, Buffer> {
    sample_region
        .map(|region| {
            Rectangle::new(
                Point::from((region.loc.x.round() as i32, region.loc.y.round() as i32)),
                (
                    region.size.w.round().max(1.0) as i32,
                    region.size.h.round().max(1.0) as i32,
                )
                    .into(),
            )
        })
        .unwrap_or_else(|| Rectangle::from_size(size.into()))
}

fn effect_context_uniforms(
    size: (i32, i32),
    content_rect: Rectangle<i32, Buffer>,
    frame: ResolvedEffectFrame,
) -> Vec<Uniform<'static>> {
    let rect_uniform = |rect: Rectangle<i32, Buffer>| {
        [
            rect.loc.x as f32,
            rect.loc.y as f32,
            rect.size.w as f32,
            rect.size.h as f32,
        ]
    };
    let clip = frame.clip.unwrap_or(EffectFrameClip {
        rect: [0.0; 4],
        radius: [0.0; 4],
    });
    vec![
        Uniform::new("effect_texture_size_phy_px", [size.0 as f32, size.1 as f32]),
        Uniform::new("effect_content_rect_phy_px", rect_uniform(content_rect)),
        Uniform::new("effect_frame_rect_phy_px", rect_uniform(frame.rect)),
        Uniform::new("effect_frame_radius_phy_px", frame.radius),
        Uniform::new("effect_frame_border_phy_px", frame.border),
        Uniform::new("effect_clip_rect_phy_px", clip.rect),
        Uniform::new("effect_clip_radius_phy_px", clip.radius),
        Uniform::new(
            "effect_has_clip",
            if frame.clip.is_some() { 1.0f32 } else { 0.0 },
        ),
        Uniform::new("effect_scale", frame.scale),
    ]
}

/// The uniforms `effect_context_uniforms` sets, for program compilation.
fn effect_context_uniform_names() -> Vec<UniformName<'static>> {
    use smithay::backend::renderer::gles::UniformType;
    [
        ("effect_texture_size_phy_px", UniformType::_2f),
        ("effect_content_rect_phy_px", UniformType::_4f),
        ("effect_frame_rect_phy_px", UniformType::_4f),
        ("effect_frame_radius_phy_px", UniformType::_4f),
        ("effect_frame_border_phy_px", UniformType::_4f),
        ("effect_clip_rect_phy_px", UniformType::_4f),
        ("effect_clip_radius_phy_px", UniformType::_4f),
        ("effect_has_clip", UniformType::_1f),
        ("effect_scale", UniformType::_1f),
    ]
    .into_iter()
    .map(|(name, ty)| UniformName::new(name, ty))
    .collect()
}

/// Renders framebuffer-orientation `source` pixels into `target` in
/// untransformed element orientation. `output_transform` is the output's
/// (non-inverted) transform: the frame target stores content pre-rotated by
/// its inverse, and drawing the staged pixels as a buffer that carries the
/// output transform undoes exactly that rotation/flip.
pub(crate) fn unrotate_captured_texture(
    renderer: &mut GlesRenderer,
    source: GlesTexture,
    output_transform: Transform,
    target: &mut GlesTexture,
    target_size: Size<i32, Buffer>,
) -> Result<(), GlesError> {
    let element = TextureRenderElement::from_static_texture(
        Id::new(),
        renderer.context_id(),
        Point::<f64, Physical>::from((0.0, 0.0)),
        source,
        1,
        output_transform,
        Some(1.0),
        None,
        Some((target_size.w, target_size.h).into()),
        None,
        Kind::Unspecified,
    );
    let mut framebuffer = renderer.bind(target)?;
    let mut damage_tracker =
        OutputDamageTracker::new((target_size.w, target_size.h), 1.0, Transform::Normal);
    damage_tracker
        .render_output(
            renderer,
            &mut framebuffer,
            0,
            &[element],
            [0.0, 0.0, 0.0, 0.0],
        )
        .map_err(|_| GlesError::FramebufferBindingError)?;
    Ok(())
}

fn align_effect_input_texture(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    canvas_size: (i32, i32),
    content_rect: Rectangle<i32, Buffer>,
    cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    let texture_size = texture.size();
    if texture_size.w == canvas_size.0 && texture_size.h == canvas_size.1 {
        return Ok(texture);
    }

    let target = effect_pipeline_target(renderer, canvas_size, cache)?;
    if texture_size == content_rect.size {
        blit_effect_input(renderer, &texture, &target, canvas_size, content_rect.loc)?;
        return Ok(target);
    }
    // A content rect of another size: the element draws the texture 1:1 and stretches its edge
    // pixels over the rest, which a blit does not reproduce.
    let mut target = target;
    let element = TextureRenderElement::from_static_texture(
        Id::new(),
        renderer.context_id(),
        Point::<f64, Physical>::from((content_rect.loc.x as f64, content_rect.loc.y as f64)),
        texture,
        1,
        Transform::Normal,
        Some(1.0),
        None,
        Some((content_rect.size.w, content_rect.size.h).into()),
        None,
        Kind::Unspecified,
    );
    let mut framebuffer = renderer.bind(&mut target)?;
    let mut damage_tracker = OutputDamageTracker::new(canvas_size, 1.0, Transform::Normal);
    damage_tracker
        .render_output(
            renderer,
            &mut framebuffer,
            0,
            &[element],
            [0.0, 0.0, 0.0, 0.0],
        )
        .map_err(|_| GlesError::FramebufferBindingError)?;
    drop(framebuffer);
    Ok(target)
}

/// Copies `texture` onto a cleared `target` at `at`, through the scratch FBOs: on NVIDIA an FBO
/// or texture made for one frame and freed the next spun in glDelete* until the GPU let go of
/// it, holding the compositor's thread for milliseconds per effect, every frame of an animation.
fn blit_effect_input(
    renderer: &mut GlesRenderer,
    texture: &GlesTexture,
    target: &GlesTexture,
    canvas_size: (i32, i32),
    at: Point<i32, Buffer>,
) -> Result<(), ShaderEffectError> {
    let size = texture.size();
    // Buffer row 0 is GL row 0 in these textures, so rows map as they are, flipped only for a
    // y-inverted source.
    let (source_y0, source_y1) = match texture.is_y_inverted() {
        true => (size.h, 0),
        false => (0, size.h),
    };
    renderer.with_context(|gl| unsafe {
        let (mut prev_draw, mut prev_read) = (0i32, 0i32);
        gl.GetIntegerv(ffi::DRAW_FRAMEBUFFER_BINDING, &mut prev_draw as *mut _);
        gl.GetIntegerv(ffi::READ_FRAMEBUFFER_BINDING, &mut prev_read as *mut _);
        gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, ensure_blur_scratch_fbo(gl));
        gl.FramebufferTexture2D(
            ffi::DRAW_FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            target.tex_id(),
            0,
        );
        gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, ensure_scratch_read_fbo(gl));
        gl.FramebufferTexture2D(
            ffi::READ_FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            texture.tex_id(),
            0,
        );
        gl.Disable(ffi::SCISSOR_TEST);
        gl.Viewport(0, 0, canvas_size.0, canvas_size.1);
        gl.ClearColor(0.0, 0.0, 0.0, 0.0);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        gl.BlitFramebuffer(
            0,
            source_y0,
            size.w,
            source_y1,
            at.x,
            at.y,
            at.x + size.w,
            at.y + size.h,
            ffi::COLOR_BUFFER_BIT,
            ffi::NEAREST,
        );
        gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, prev_read as u32);
        gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, prev_draw as u32);
        gl.Enable(ffi::SCISSOR_TEST);
    })?;
    Ok(())
}

fn requested_effect_output_size(
    sample_region: Option<Rectangle<f64, Buffer>>,
    output_size: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    output_size.or_else(|| {
        sample_region.map(|region| (region.size.w.round() as i32, region.size.h.round() as i32))
    })
}

fn effect_input_renders_directly_to_requested_size(input: &EffectInput) -> bool {
    matches!(
        input,
        EffectInput::Shader(_) | EffectInput::Image(_) | EffectInput::State(_)
    )
}

fn apply_texture_shader_stage(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    size: (i32, i32),
    stage: &ShaderStage,
    ctx: &mut EffectExecutionContext,
    mut cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    if !stage.textures.is_empty() {
        let mut textures = Vec::with_capacity(stage.textures.len());
        for (name, input) in &stage.textures {
            textures.push((
                name.clone(),
                resolve_effect_input(renderer, input, ctx, size, cache.as_deref_mut())?,
            ));
        }
        return apply_multi_texture_shader_stage(
            renderer,
            texture,
            textures,
            size,
            ctx.content_rect,
            ctx.frame,
            stage,
            cache,
        );
    }
    let program = compile_texture_stage_program(renderer, stage)?;
    let mut uniforms = effect_context_uniforms(size, ctx.content_rect, ctx.frame);
    for (name, value) in &stage.uniforms {
        append_shader_uniform_values(&mut uniforms, name, value);
    }
    apply_texture_program(
        renderer,
        texture,
        size,
        program,
        uniforms,
        cache,
        "effect-texture-shader",
    )
}

fn apply_multi_texture_shader_stage(
    renderer: &mut GlesRenderer,
    current: GlesTexture,
    textures: Vec<(String, GlesTexture)>,
    size: (i32, i32),
    content_rect: Rectangle<i32, Buffer>,
    frame: ResolvedEffectFrame,
    stage: &ShaderStage,
    cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    let frame_rect = frame.rect;
    let clip = frame.clip.unwrap_or(EffectFrameClip {
        rect: [0.0; 4],
        radius: [0.0; 4],
    });
    let program = multi_texture_stage_program(renderer, stage)?;
    if program.renderer_context_id != renderer.context_id() {
        return Err(ShaderEffectError::RendererContextMismatch);
    }
    let target = effect_pipeline_target(renderer, size, cache)?;
    renderer.with_context(|gl| unsafe {
        with_gpu_timing_gl_span(gl, "effect-multi-texture-shader", size, || {
            while gl.GetError() != ffi::NO_ERROR {}
            gl.Disable(ffi::BLEND);
            gl.Disable(ffi::SCISSOR_TEST);

            let fbo = ensure_blur_scratch_fbo(gl);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);
            gl.FramebufferTexture2D(
                ffi::DRAW_FRAMEBUFFER,
                ffi::COLOR_ATTACHMENT0,
                ffi::TEXTURE_2D,
                target.tex_id(),
                0,
            );
            gl.Viewport(0, 0, size.0, size.1);
            gl.UseProgram(program.program);
            gl.Uniform1i(program.uniform_tex, 0);
            gl.Uniform2f(program.uniform_texture_size, size.0 as f32, size.1 as f32);
            gl.Uniform4f(
                program.uniform_content_rect,
                content_rect.loc.x as f32,
                content_rect.loc.y as f32,
                content_rect.size.w as f32,
                content_rect.size.h as f32,
            );
            gl.Uniform4f(
                program.uniform_frame_rect,
                frame_rect.loc.x as f32,
                frame_rect.loc.y as f32,
                frame_rect.size.w as f32,
                frame_rect.size.h as f32,
            );
            for (location, value) in program.uniform_frame_shape.iter().zip([
                frame.radius,
                frame.border,
                clip.rect,
                clip.radius,
            ]) {
                gl.Uniform4f(*location, value[0], value[1], value[2], value[3]);
            }
            gl.Uniform1f(
                program.uniform_has_clip,
                if frame.clip.is_some() { 1.0 } else { 0.0 },
            );
            gl.Uniform1f(program.uniform_scale, frame.scale);

            for (index, ((_, location), (_, texture))) in program
                .texture_uniforms
                .iter()
                .zip(textures.iter())
                .enumerate()
            {
                let unit = index + 1;
                gl.ActiveTexture(ffi::TEXTURE0 + unit as u32);
                gl.BindTexture(ffi::TEXTURE_2D, texture.tex_id());
                gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
                gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
                gl.Uniform1i(*location, unit as i32);
            }
            for (name, location) in &program.value_uniforms {
                if let Some(value) = stage.uniforms.get(name) {
                    match value {
                        ShaderUniformValue::Float(value) => gl.Uniform1f(*location, *value),
                        ShaderUniformValue::Vec2(value) => {
                            gl.Uniform2f(*location, value[0], value[1])
                        }
                        ShaderUniformValue::Vec3(value) => {
                            gl.Uniform3f(*location, value[0], value[1], value[2])
                        }
                        ShaderUniformValue::Vec4(value) => {
                            gl.Uniform4f(*location, value[0], value[1], value[2], value[3])
                        }
                        ShaderUniformValue::FloatArray(values) => {
                            gl.Uniform1fv(*location, values.len() as i32, values.as_ptr())
                        }
                        ShaderUniformValue::Vec2Array(values) => {
                            gl.Uniform2fv(*location, values.len() as i32, values.as_ptr().cast())
                        }
                        ShaderUniformValue::Vec3Array(values) => {
                            gl.Uniform3fv(*location, values.len() as i32, values.as_ptr().cast())
                        }
                        ShaderUniformValue::Vec4Array(values) => {
                            gl.Uniform4fv(*location, values.len() as i32, values.as_ptr().cast())
                        }
                    }
                }
            }

            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, current.tex_id());
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            let vertices: [f32; 12] = [0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0];
            gl.EnableVertexAttribArray(program.attrib_vert as u32);
            gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
            gl.VertexAttribPointer(
                program.attrib_vert as u32,
                2,
                ffi::FLOAT,
                ffi::FALSE,
                0,
                vertices.as_ptr().cast(),
            );
            gl.DrawArrays(ffi::TRIANGLES, 0, 6);

            for unit in 0..=textures.len() {
                gl.ActiveTexture(ffi::TEXTURE0 + unit as u32);
                gl.BindTexture(ffi::TEXTURE_2D, 0);
            }
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.DisableVertexAttribArray(program.attrib_vert as u32);
            gl.UseProgram(0);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, 0);
            gl.Enable(ffi::SCISSOR_TEST);
        });
        Ok::<_, GlesError>(())
    })??;
    Ok(target)
}

fn apply_shader_input_stage(
    renderer: &mut GlesRenderer,
    size: (i32, i32),
    stage: &ShaderStage,
    frame: ResolvedEffectFrame,
    cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    timescope::scope!("effect shader input stage");
    let effect = CompiledEffect {
        input: EffectInput::Shader(stage.clone()),
        capture_padding: 0,
        invalidate: EffectInvalidationPolicy::Always,
        pipeline: Vec::new(),
        alpha: crate::ssd::EffectAlphaMode::Opaque,
    };
    let spec = ShaderEffectSpec {
        rect: Rectangle::new(Point::from((0, 0)), size.into()),
        geometry: Rectangle::new(Point::from((0, 0)), size.into()),
        framebuffer_regions: Vec::new(),
        framebuffer_capture_padding: 0,
        shader: effect,
        alpha_bits: 1.0f32.to_bits(),
        render_scale: 1.0,
        clip_rect: None,
        clip_radius: 0.0,
        // The input shader draws the whole working texture, which is the
        // pixel path's frame; carry the shape over.
        frame: EffectFrame {
            rect: None,
            radius: frame.radius,
            border: frame.border,
            clip: frame.clip,
            scale: frame.scale,
        },
    };
    let mut state = ShaderEffectElementState::default();
    let element = state.element(renderer, spec)?;
    with_gpu_timing_renderer_span(renderer, "effect-shader-input", size, |renderer| {
        renderer.with_deferred_frame_flushes(|renderer| {
            let mut target = effect_pipeline_target(renderer, size, cache)?;
            let mut framebuffer = renderer.bind(&mut target)?;
            let mut damage_tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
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
            Ok(target)
        })
    })
}

fn apply_noise_stage(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    size: (i32, i32),
    content_rect: Rectangle<i32, Buffer>,
    frame: ResolvedEffectFrame,
    noise: NoiseStage,
    cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    match noise.kind {
        NoiseKind::Salt => {
            let program = compile_noise_salt_program(renderer)?;
            apply_texture_program(
                renderer,
                texture,
                size,
                program,
                {
                    let mut uniforms = effect_context_uniforms(size, content_rect, frame);
                    uniforms.push(Uniform::new("noise_amount", noise.amount));
                    uniforms
                },
                cache,
                "effect-noise",
            )
        }
    }
}

/// One pass: each pixel becomes the mean of the taps along the streak
/// through it. The streak is in logical pixels; the frame's scale makes it
/// texture pixels.
fn apply_directional_blur_stage(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    size: (i32, i32),
    content_rect: Rectangle<i32, Buffer>,
    frame: ResolvedEffectFrame,
    blur: crate::ssd::DirectionalBlur,
    cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    let (x, y) = (blur.x * frame.scale, blur.y * frame.scale);
    let length = x.hypot(y);
    if !length.is_finite() || length < 1e-3 {
        return Ok(texture);
    }
    let taps = super::motion_blur::taps(length) as f32;
    let program = compile_directional_blur_program(renderer)?;
    let mut uniforms = effect_context_uniforms(size, content_rect, frame);
    uniforms.push(Uniform::new(
        "blur_step_uv",
        [
            x / taps / size.0.max(1) as f32,
            y / taps / size.1.max(1) as f32,
        ],
    ));
    uniforms.push(Uniform::new("blur_taps", taps));
    apply_texture_program(
        renderer,
        texture,
        size,
        program,
        uniforms,
        cache,
        "effect-directional-blur",
    )
}

fn apply_blend_stage(
    renderer: &mut GlesRenderer,
    current: GlesTexture,
    other: GlesTexture,
    size: (i32, i32),
    mode: BlendMode,
    alpha: f32,
    cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    timescope::scope!("effect blend stage");
    let programs = blend_shader_programs(renderer)?;
    if programs.renderer_context_id != renderer.context_id() {
        return Err(ShaderEffectError::RendererContextMismatch);
    }

    let target = effect_pipeline_target(renderer, size, cache)?;
    renderer.with_context(|gl| unsafe {
        with_gpu_timing_gl_span(gl, "effect-blend", size, || {
            while gl.GetError() != ffi::NO_ERROR {}

            gl.Disable(ffi::BLEND);
            gl.Disable(ffi::SCISSOR_TEST);
            gl.ActiveTexture(ffi::TEXTURE0);

            let fbo = ensure_blur_scratch_fbo(gl);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);
            gl.FramebufferTexture2D(
                ffi::DRAW_FRAMEBUFFER,
                ffi::COLOR_ATTACHMENT0,
                ffi::TEXTURE_2D,
                target.tex_id(),
                0,
            );

            gl.Viewport(0, 0, size.0, size.1);
            gl.UseProgram(programs.program.program);
            gl.Uniform1i(programs.program.uniform_tex, 0);
            gl.Uniform1i(programs.program.uniform_tex2, 1);
            gl.Uniform1f(programs.program.uniform_blend_mode, blend_mode_value(mode));
            gl.Uniform1f(programs.program.uniform_blend_alpha, alpha.clamp(0.0, 1.0));

            let vertices: [f32; 12] = [0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0];
            gl.EnableVertexAttribArray(programs.program.attrib_vert as u32);
            gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
            gl.VertexAttribPointer(
                programs.program.attrib_vert as u32,
                2,
                ffi::FLOAT,
                ffi::FALSE,
                0,
                vertices.as_ptr().cast(),
            );

            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, current.tex_id());
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);

            gl.ActiveTexture(ffi::TEXTURE1);
            gl.BindTexture(ffi::TEXTURE_2D, other.tex_id());
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);

            gl.DrawArrays(ffi::TRIANGLES, 0, 6);

            gl.BindTexture(ffi::TEXTURE_2D, 0);
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, 0);
            gl.DisableVertexAttribArray(programs.program.attrib_vert as u32);
            gl.UseProgram(0);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, 0);
            gl.Enable(ffi::SCISSOR_TEST);
        });
        Ok::<_, GlesError>(())
    })??;

    Ok(target)
}

fn blend_mode_value(mode: BlendMode) -> f32 {
    match mode {
        BlendMode::Normal => 0.0,
        BlendMode::Add => 1.0,
        BlendMode::Screen => 2.0,
        BlendMode::Multiply => 3.0,
    }
}

fn apply_texture_program(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    size: (i32, i32),
    program: GlesTexProgram,
    uniforms: Vec<Uniform<'static>>,
    cache: Option<&mut EffectPipelineCache>,
    timing_label: &'static str,
) -> Result<GlesTexture, ShaderEffectError> {
    apply_texture_program_region(
        renderer,
        texture,
        size,
        None,
        program,
        uniforms,
        cache,
        timing_label,
    )
}

fn apply_texture_program_region(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    output_size: (i32, i32),
    source_region: Option<Rectangle<f64, Buffer>>,
    program: GlesTexProgram,
    uniforms: Vec<Uniform<'static>>,
    cache: Option<&mut EffectPipelineCache>,
    timing_label: &'static str,
) -> Result<GlesTexture, ShaderEffectError> {
    timescope::scope!("effect texture program");
    with_gpu_timing_renderer_span(renderer, timing_label, output_size, |renderer| {
        let target = effect_pipeline_target(renderer, output_size, cache)?;
        let source_region =
            source_region.unwrap_or_else(|| Rectangle::from_size(texture.size().to_f64()));
        renderer.render_texture_to_texture(
            &texture,
            &target,
            source_region,
            Some(&program),
            &uniforms,
        )?;
        Ok(target)
    })
}

fn effect_pipeline_target(
    renderer: &mut GlesRenderer,
    size: (i32, i32),
    cache: Option<&mut EffectPipelineCache>,
) -> Result<GlesTexture, ShaderEffectError> {
    match cache {
        Some(cache) => cache.target(renderer, size),
        None => Ok(Offscreen::<GlesTexture>::create_buffer(
            renderer,
            Fourcc::Abgr8888,
            size.into(),
        )?),
    }
}

pub fn solid_white_texture(renderer: &mut GlesRenderer) -> Result<GlesTexture, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<SolidWhiteTextureCache>()
        .is_none()
    {
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(SolidWhiteTextureCache::default);
    }

    if let Some(texture) = renderer
        .egl_context()
        .user_data()
        .get::<SolidWhiteTextureCache>()
        .expect("solid white texture cache should exist")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return Ok(texture);
    }

    let rgba = [16u8, 19u8, 25u8, 255u8];
    let texture = renderer.import_memory(&rgba, Fourcc::Abgr8888, (1, 1).into(), false)?;
    *renderer
        .egl_context()
        .user_data()
        .get::<SolidWhiteTextureCache>()
        .expect("solid white texture cache should exist")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(texture.clone());
    Ok(texture)
}

fn load_image_texture(
    renderer: &mut GlesRenderer,
    path: &str,
    size: (i32, i32),
) -> Result<GlesTexture, ShaderEffectError> {
    if renderer
        .egl_context()
        .user_data()
        .get::<ImageTextureCache>()
        .is_none()
    {
        renderer
            .egl_context()
            .user_data()
            .insert_if_missing(ImageTextureCache::default);
    }

    let cache_key = (path.to_string(), size.0, size.1);
    if let Some(texture) = renderer
        .egl_context()
        .user_data()
        .get::<ImageTextureCache>()
        .expect("image texture cache should exist")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&cache_key)
        .cloned()
    {
        return Ok(texture);
    }

    let bytes = fs::read(path).map_err(|source| ShaderEffectError::ReadShader {
        path: path.to_string(),
        source,
    })?;
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    let rgba = match extension.as_deref() {
        Some("png") => decode_png_and_scale(&bytes, size.0, size.1),
        Some("svg") => decode_svg_and_scale(&bytes, size.0, size.1),
        _ => decode_png_and_scale(&bytes, size.0, size.1),
    }
    .ok_or_else(|| ShaderEffectError::ImageDecode {
        path: path.to_string(),
    })?;

    let texture = renderer.import_memory(&rgba, Fourcc::Abgr8888, size.into(), false)?;
    renderer
        .egl_context()
        .user_data()
        .get::<ImageTextureCache>()
        .expect("image texture cache should exist")
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(cache_key, texture.clone());
    Ok(texture)
}

fn decode_png_and_scale(bytes: &[u8], target_width: i32, target_height: i32) -> Option<Vec<u8>> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer).ok()?;
    let source = &buffer[..info.buffer_size()];
    let rgba = match info.color_type {
        ColorType::Rgba => source.to_vec(),
        ColorType::Rgb => source
            .chunks_exact(3)
            .flat_map(|chunk| [chunk[0], chunk[1], chunk[2], 255])
            .collect(),
        ColorType::GrayscaleAlpha => source
            .chunks_exact(2)
            .flat_map(|chunk| [chunk[0], chunk[0], chunk[0], chunk[1]])
            .collect(),
        ColorType::Grayscale => source
            .iter()
            .flat_map(|value| [*value, *value, *value, 255])
            .collect(),
        _ => return None,
    };

    Some(scale_rgba(
        &rgba,
        info.width as i32,
        info.height as i32,
        target_width,
        target_height,
    ))
}

fn decode_svg_and_scale(bytes: &[u8], target_width: i32, target_height: i32) -> Option<Vec<u8>> {
    let options = usvg::Options::default();
    let tree = usvg::Tree::from_data(bytes, &options).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(target_width as u32, target_height as u32)?;
    let size = tree.size();
    let sx = target_width as f32 / size.width();
    let sy = target_height as f32 / size.height();
    let transform = tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(pixmap.data().to_vec())
}

fn scale_rgba(
    rgba: &[u8],
    source_width: i32,
    source_height: i32,
    target_width: i32,
    target_height: i32,
) -> Vec<u8> {
    if source_width == target_width && source_height == target_height {
        return rgba.to_vec();
    }

    let mut scaled = vec![0u8; (target_width * target_height * 4) as usize];
    for y in 0..target_height {
        for x in 0..target_width {
            let source_x = ((x as f32 / target_width as f32) * source_width as f32).floor() as i32;
            let source_y =
                ((y as f32 / target_height as f32) * source_height as f32).floor() as i32;
            let source_x = source_x.clamp(0, source_width - 1);
            let source_y = source_y.clamp(0, source_height - 1);
            let source_index = ((source_y * source_width + source_x) * 4) as usize;
            let target_index = ((y * target_width + x) * 4) as usize;
            scaled[target_index..target_index + 4]
                .copy_from_slice(&rgba[source_index..source_index + 4]);
        }
    }
    scaled
}

/// Debug probe (SHOJI_GAP_STAGE_READBACK): read the 3 right-edge pixels of
/// the middle row of `tex` and log them, to find which pipeline stage stops
/// writing the last column. No-op cost is one env lookup at each gate site.
fn gap_stage_readback(renderer: &mut GlesRenderer, label: &str, tex: &GlesTexture) {
    let tex = tex.clone();
    let _ = renderer.with_context(|gl| unsafe {
        let size = tex.size();
        if size.w < 1 || size.h < 1 {
            return;
        }
        let mut prev_read_fbo = 0i32;
        gl.GetIntegerv(ffi::READ_FRAMEBUFFER_BINDING, &mut prev_read_fbo);
        let fbo = ensure_blur_scratch_fbo(gl);
        gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, fbo);
        gl.FramebufferTexture2D(
            ffi::READ_FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            tex.tex_id(),
            0,
        );
        let w = 3.min(size.w);
        let mut pixels = [0u8; 3 * 4];
        gl.ReadPixels(
            size.w - w,
            size.h / 2,
            w,
            1,
            ffi::RGBA,
            ffi::UNSIGNED_BYTE,
            pixels.as_mut_ptr().cast(),
        );
        gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, prev_read_fbo as u32);
        let mut row = [[0u8; 4]; 3];
        for (i, px) in pixels.chunks_exact(4).enumerate() {
            row[i] = [px[0], px[1], px[2], px[3]];
        }
        tracing::info!(
            label,
            tex_size = ?size,
            right_mid_row = ?row,
            "gap debug stage right-edge readback"
        );
    });
}

fn preblur_backdrop_texture(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    size: (i32, i32),
    radius: i32,
    passes: i32,
    pyramid_cache: Option<&mut Vec<Option<GlesTexture>>>,
    defer_last_upsample: bool,
) -> Result<(GlesTexture, Option<DeferredUpsample>), ShaderEffectError> {
    if radius <= 0 || passes <= 0 {
        return Ok((texture, None));
    }

    let programs = blur_shader_programs(renderer)?;
    let passes = passes.clamp(1, 8) as usize;
    let offset = radius.max(1) as f32;
    if programs.renderer_context_id != renderer.context_id() {
        return Err(ShaderEffectError::RendererContextMismatch);
    }

    if let Some(pyramid) = pyramid_cache {
        return preblur_using_pyramid(
            renderer,
            texture,
            size,
            &programs,
            passes,
            offset,
            pyramid,
            defer_last_upsample,
        );
    }

    // Uncached fallback for callers that do not own persistent pipeline
    // state. Live framebuffer backdrops use the cached pyramid path above.
    let (sizes, plan) = kawase_plan(size, passes);
    let mut levels: Vec<Option<GlesTexture>> = vec![None; sizes.len()];
    levels[0] = Some(texture);
    for pass in plan {
        let source = levels[pass.from]
            .clone()
            .expect("a kawase pass reads a level an earlier pass wrote");
        let program = if pass.up {
            &programs.up
        } else {
            &programs.down
        };
        levels[pass.to] = Some(blur_texture_pass(
            renderer,
            source,
            sizes[pass.to],
            program,
            pass.half_pixel,
            offset,
        )?);
    }

    Ok((levels[0].take().expect("the last upsample writes level 0"), None))
}

/// One pass of the dual-Kawase chain: it reads pyramid level `from` and
/// writes level `to`, one level smaller going down and one larger going up.
#[derive(Debug, Clone, Copy, PartialEq)]
struct KawasePass {
    up: bool,
    from: usize,
    to: usize,
    half_pixel: [f32; 2],
}

/// The level sizes (level 0 is the source) and the passes of a blur with
/// `passes` halvings. `half_pixel` is half a texel of the pass's target in
/// both directions, as KWin and Hyprland (`src/render/gl/blur/Kawase.cpp`)
/// have it: the upsample reads a level half its target's size, and half a
/// texel of that puts its eight taps twice as far apart, far enough that the
/// gaps between them show the source through as a grid.
fn kawase_plan(source_size: (i32, i32), passes: usize) -> (Vec<(i32, i32)>, Vec<KawasePass>) {
    let mut sizes = vec![(source_size.0.max(1), source_size.1.max(1))];
    for i in 1..=passes {
        let (w, h) = sizes[i - 1];
        sizes.push((max(1, w / 2), max(1, h / 2)));
    }
    let half_pixel = |level: usize| {
        let (w, h) = sizes[level];
        [0.5 / w as f32, 0.5 / h as f32]
    };
    let down = (1..=passes).map(|to| KawasePass {
        up: false,
        from: to - 1,
        to,
        half_pixel: half_pixel(to),
    });
    let up = (0..passes).rev().map(|to| KawasePass {
        up: true,
        from: to + 1,
        to,
        half_pixel: half_pixel(to),
    });
    let plan = down.chain(up).collect();
    (sizes, plan)
}

/// Reuses textures held in `pyramid` across frames, made again only for a level whose size
/// changed. Level 0 is the result, at the source's size, and levels 1 to `passes` are each half
/// the one before: source, then down to `pyramid[passes]`, then back up to `pyramid[0]`. With
/// `defer_last_upsample` the way up stops at level 1, which is returned with what the display
/// draw needs to do the last upsample itself, and level 0 is not kept.
#[allow(clippy::too_many_arguments)]
fn preblur_using_pyramid(
    renderer: &mut GlesRenderer,
    source: GlesTexture,
    source_size: (i32, i32),
    programs: &BlurShaderPrograms,
    passes: usize,
    offset: f32,
    pyramid: &mut Vec<Option<GlesTexture>>,
    defer_last_upsample: bool,
) -> Result<(GlesTexture, Option<DeferredUpsample>), ShaderEffectError> {
    let (sizes, plan) = kawase_plan(source_size, passes);
    prepare_blur_pyramid(renderer, pyramid, &sizes, !defer_last_upsample)?;

    let stage_readback = crate::env_flag!("SHOJI_GAP_STAGE_READBACK") && {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static TICK: AtomicUsize = AtomicUsize::new(0);
        TICK.fetch_add(1, Ordering::Relaxed).is_multiple_of(600)
    };

    let level = |pyramid: &[Option<GlesTexture>], index: usize| {
        pyramid[index]
            .clone()
            .expect("prepare_blur_pyramid made every level a pass writes")
    };
    let mut deferred = None;
    for pass in plan {
        if defer_last_upsample && pass.up && pass.to == 0 {
            deferred = Some(DeferredUpsample {
                size: Size::from(source_size),
                half_pixel: pass.half_pixel,
                offset,
            });
            break;
        }
        let source_tex = if pass.from == 0 {
            source.clone()
        } else {
            level(pyramid, pass.from)
        };
        let target = level(pyramid, pass.to);
        let (label, program) = if pass.up {
            ("blur-upsample-pass", &programs.up)
        } else {
            ("blur-downsample-pass", &programs.down)
        };
        blur_texture_pass_into(
            renderer,
            &source_tex,
            &target,
            sizes[pass.to],
            label,
            program,
            pass.half_pixel,
            offset,
        )?;
        if stage_readback {
            let direction = if pass.up { "up" } else { "down" };
            gap_stage_readback(renderer, &format!("blur-{direction}-{}", pass.to), &target);
        }
    }

    let result = level(pyramid, if deferred.is_some() { 1 } else { 0 });
    Ok((result, deferred))
}

/// Makes `pyramid` hold one texture of each size in `sizes`, keeping those already that size;
/// level 0 only when `top`, and none past the last size, so fewer passes free the rest.
fn prepare_blur_pyramid(
    renderer: &mut GlesRenderer,
    pyramid: &mut Vec<Option<GlesTexture>>,
    sizes: &[(i32, i32)],
    top: bool,
) -> Result<(), ShaderEffectError> {
    pyramid.resize(sizes.len(), None);
    for (index, &(w, h)) in sizes.iter().enumerate() {
        if index == 0 && !top {
            pyramid[0] = None;
            continue;
        }
        if pyramid[index]
            .as_ref()
            .is_some_and(|texture| (texture.size().w, texture.size().h) == (w, h))
        {
            continue;
        }
        pyramid[index] = Some(<GlesRenderer as Offscreen<GlesTexture>>::create_buffer(
            renderer,
            Fourcc::Abgr8888,
            (w, h).into(),
        )?);
    }
    Ok(())
}

/// Down/up-sample blur kernel that writes into a pre-allocated `target`
/// texture. The non-cached `blur_texture_pass` is a thin wrapper that
/// allocates `target` first then delegates here.
fn blur_texture_pass_into(
    renderer: &mut GlesRenderer,
    source: &GlesTexture,
    target: &GlesTexture,
    output_size: (i32, i32),
    timing_label: &'static str,
    program: &BlurProgramInternal,
    half_pixel: [f32; 2],
    offset: f32,
) -> Result<(), ShaderEffectError> {
    let source_tex_id = source.tex_id();
    let target_tex_id = target.tex_id();

    renderer.with_context(|gl| unsafe {
        with_gpu_timing_gl_span(gl, timing_label, output_size, || {
            while gl.GetError() != ffi::NO_ERROR {}

            gl.Disable(ffi::BLEND);
            gl.Disable(ffi::SCISSOR_TEST);
            gl.ActiveTexture(ffi::TEXTURE0);

            let fbo = ensure_blur_scratch_fbo(gl);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);
            gl.FramebufferTexture2D(
                ffi::DRAW_FRAMEBUFFER,
                ffi::COLOR_ATTACHMENT0,
                ffi::TEXTURE_2D,
                target_tex_id,
                0,
            );

            gl.Viewport(0, 0, output_size.0, output_size.1);
            gl.UseProgram(program.program);
            gl.Uniform1i(program.uniform_tex, 0);
            gl.Uniform2f(program.uniform_half_pixel, half_pixel[0], half_pixel[1]);
            gl.Uniform1f(program.uniform_offset, offset);

            let vertices: [f32; 12] = [0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0];
            gl.EnableVertexAttribArray(program.attrib_vert as u32);
            gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
            gl.VertexAttribPointer(
                program.attrib_vert as u32,
                2,
                ffi::FLOAT,
                ffi::FALSE,
                0,
                vertices.as_ptr().cast(),
            );

            gl.BindTexture(ffi::TEXTURE_2D, source_tex_id);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(
                ffi::TEXTURE_2D,
                ffi::TEXTURE_WRAP_S,
                ffi::CLAMP_TO_EDGE as i32,
            );
            gl.TexParameteri(
                ffi::TEXTURE_2D,
                ffi::TEXTURE_WRAP_T,
                ffi::CLAMP_TO_EDGE as i32,
            );
            gl.DrawArrays(ffi::TRIANGLES, 0, 6);

            gl.DisableVertexAttribArray(program.attrib_vert as u32);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, 0);
        });
    })?;

    Ok(())
}

fn blur_texture_pass(
    renderer: &mut GlesRenderer,
    texture: GlesTexture,
    output_size: (i32, i32),
    program: &BlurProgramInternal,
    half_pixel: [f32; 2],
    offset: f32,
) -> Result<GlesTexture, ShaderEffectError> {
    // Uncached fallback. Live framebuffer backdrops reuse textures via
    // `blur_texture_pass_into` directly.
    let target =
        Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, output_size.into())?;
    blur_texture_pass_into(
        renderer,
        &texture,
        &target,
        output_size,
        "blur-pass",
        program,
        half_pixel,
        offset,
    )?;
    Ok(target)
}

#[cfg(test)]
mod layer_cache_key_tests {

    use super::*;

    const ID: &str = "InnerClientId { ptr: 0x562f09941360, alive: true }:42";

    fn lower(output: &str, id: &str, index: usize, size: &str) -> String {
        format!("__layer_background_effect_{output}_{id}_{index}_{size}")
    }

    fn top(output: &str, id: &str, size: &str) -> String {
        format!("__layer_background_effect_{output}_{id}_top_{size}")
    }

    #[test]
    fn variant_prefix_names_the_layer_on_its_output() {
        assert_eq!(
            layer_backdrop_variant_prefix(&lower("HDMI-A-3", ID, 1, "3840x2160")),
            Some(format!("__layer_background_effect_HDMI-A-3_{ID}_").as_str())
        );
        assert_eq!(
            layer_backdrop_variant_prefix(&top("eDP-1", ID, "743x44")),
            Some(format!("__layer_background_effect_eDP-1_{ID}_").as_str())
        );
        assert_eq!(layer_backdrop_variant_prefix("no-underscores"), None);
    }

    #[test]
    fn stale_variants_are_other_sizes_positions_and_kinds_of_the_same_layer() {
        let current = lower("DP-1", ID, 1, "1520x471");
        let stale = [
            format!("tty:layer-lower:{}", lower("DP-1", ID, 0, "1520x471")),
            format!("tty:layer-lower:{}", lower("DP-1", ID, 1, "1520x427")),
            format!("tty:layer-top:{}", top("DP-1", ID, "1520x471")),
            format!("winit:layer-lower:{}", lower("DP-1", ID, 2, "1520x471")),
        ];
        for key in &stale {
            assert!(is_stale_layer_pipeline_variant(key, &current), "{key}");
        }
        let kept = [
            format!("tty:layer-lower:{current}"),
            format!("tty:layer-lower:{}", lower("eDP-1", ID, 0, "1520x471")),
            format!(
                "tty:layer-lower:{}",
                lower(
                    "DP-1",
                    "InnerClientId { ptr: 0x562f09941360, alive: true }:4",
                    0,
                    "1520x471"
                )
            ),
            format!("tty:window-backdrop:0x26:{current}"),
        ];
        for key in &kept {
            assert!(!is_stale_layer_pipeline_variant(key, &current), "{key}");
        }
    }

    #[test]
    fn a_layer_id_never_matches_a_longer_id_with_the_same_start() {
        let short = "InnerClientId { ptr: 0x562f09941360, alive: true }:4";
        assert!(key_names_layer(&lower("eDP-1", ID, 0, "1920x1080"), ID));
        assert!(!key_names_layer(&lower("eDP-1", ID, 0, "1920x1080"), short));
        assert!(key_names_layer(
            &format!("winit:layer-effect:eDP-1:{ID}:behind"),
            ID
        ));
        assert!(!key_names_layer(
            &format!("winit:layer-effect:eDP-1:{ID}:behind"),
            short
        ));
    }

    #[test]
    fn the_most_recently_used_other_variant_is_kept() {
        assert_eq!(
            most_recent_variant([("a", 3), ("b", 9), ("c", 5)].into_iter()),
            Some("b")
        );
        assert_eq!(most_recent_variant(std::iter::empty()), None);
        let current = top("DP-1", ID, "1920x515");
        let lower_key = format!("tty:layer-lower:{}", lower("DP-1", ID, 0, "1920x515"));
        assert_eq!(
            stale_variant_backdrop_key(&lower_key, &current),
            Some(lower("DP-1", ID, 0, "1920x515").as_str())
        );
        assert_eq!(
            stale_variant_backdrop_key(&format!("tty:layer-top:{current}"), &current),
            None
        );
    }

    #[test]
    fn layer_and_popup_slots_under_the_window_effect_path_are_told_apart() {
        let layer_slot = format!("tty:window-effect:eDP-1:{ID}:layer-behind");
        let popup_slot = format!("tty:window-effect:eDP-1:{ID}:popup-in-front");
        let window_slot = "tty:window-effect:eDP-1:0x26:behind";
        assert!(is_layer_pipeline_key(&layer_slot));
        assert!(!is_popup_pipeline_key(&layer_slot));
        assert!(is_popup_pipeline_key(&popup_slot));
        assert!(!is_layer_pipeline_key(&popup_slot));
        assert!(!is_layer_pipeline_key(window_slot));
        assert!(!is_popup_pipeline_key(window_slot));
        assert!(is_popup_pipeline_key(&format!(
            "winit:popup-effect:eDP-1:{ID}:popup-behind"
        )));
    }

    #[test]
    fn only_layer_pipelines_are_swept() {
        assert!(is_layer_pipeline_key(&format!(
            "tty:layer-top:{}",
            top("eDP-1", ID, "743x44")
        )));
        assert!(is_layer_pipeline_key(&format!(
            "tty:layer-lower:{}",
            lower("eDP-1", ID, 0, "1x1")
        )));
        assert!(is_layer_pipeline_key(&format!(
            "winit:layer-effect:eDP-1:{ID}:behind"
        )));
        assert!(!is_layer_pipeline_key("tty:window-backdrop:0x26:key"));
        assert!(!is_layer_pipeline_key("tty:protocol-window:0x26:key"));
        assert!(!is_layer_pipeline_key("winit:window-backdrop:0x26:key"));
    }
}

#[cfg(test)]
mod multi_texture_program_tests {
    use super::*;

    thread_local! {
        static DELETED_PROGRAMS: RefCell<Vec<ffi::types::GLuint>> = const { RefCell::new(Vec::new()) };
    }

    extern "system" fn record_program_deletion(program: ffi::types::GLuint) {
        DELETED_PROGRAMS.with(|deleted| deleted.borrow_mut().push(program));
    }

    fn mock_gl() -> ffi::Gles2 {
        DELETED_PROGRAMS.with(|deleted| deleted.borrow_mut().clear());
        ffi::Gles2::load_with(|name| match name {
            "glDeleteProgram" => record_program_deletion as *const () as *const std::ffi::c_void,
            _ => std::ptr::null(),
        })
    }

    fn program(cache: &MultiTextureStageProgramCache, id: u32) -> Arc<MultiTextureStageProgram> {
        Arc::new(MultiTextureStageProgram {
            program: id,
            uniform_tex: -1,
            uniform_texture_size: -1,
            uniform_content_rect: -1,
            uniform_frame_rect: -1,
            uniform_frame_shape: [-1; 4],
            uniform_has_clip: -1,
            uniform_scale: -1,
            texture_uniforms: Vec::new(),
            value_uniforms: Vec::new(),
            attrib_vert: -1,
            renderer_context_id: ContextId::new(),
            retired_programs: cache.retired_programs.clone(),
        })
    }

    #[test]
    fn eviction_waits_for_the_last_draw_reference() {
        let gl = mock_gl();
        let cache = MultiTextureStageProgramCache::default();
        let drawing = program(&cache, 7);
        cache
            .programs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert("stage".into(), drawing.clone());
        cache.programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove("stage");
        assert!(cache.retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty());
        // The mocked GL function just records deletion, so no real context is needed.
        unsafe { delete_retired_multi_texture_programs(&gl, &cache.retired_programs) };
        assert!(DELETED_PROGRAMS.with(|deleted| deleted.borrow().is_empty()));

        drop(drawing);
        assert_eq!(*cache.retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner), vec![7]);
        // Dropping ownership must not itself make any GL call.
        assert!(DELETED_PROGRAMS.with(|deleted| deleted.borrow().is_empty()));
        unsafe { delete_retired_multi_texture_programs(&gl, &cache.retired_programs) };
        unsafe { delete_retired_multi_texture_programs(&gl, &cache.retired_programs) };
        assert_eq!(
            DELETED_PROGRAMS.with(|deleted| deleted.borrow().clone()),
            vec![7]
        );
    }

    #[test]
    fn repeated_retry_evictions_delete_every_program_once() {
        let gl = mock_gl();
        let cache = MultiTextureStageProgramCache::default();
        for id in 1..=32 {
            cache
                .programs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert("stage".into(), program(&cache, id));
            cache.programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove("stage");
            unsafe { delete_retired_multi_texture_programs(&gl, &cache.retired_programs) };
            assert!(cache.retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty());
        }
        assert_eq!(
            DELETED_PROGRAMS.with(|deleted| deleted.borrow().clone()),
            (1..=32).collect::<Vec<_>>()
        );
    }

    #[test]
    fn cleanup_is_scoped_to_the_owning_context() {
        let gl = mock_gl();
        let first = MultiTextureStageProgramCache::default();
        let second = MultiTextureStageProgramCache::default();
        // Unrelated contexts may allocate the same numeric GL name.
        drop(program(&first, 7));
        drop(program(&second, 7));
        unsafe { delete_retired_multi_texture_programs(&gl, &first.retired_programs) };
        assert!(first.retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty());
        assert_eq!(*second.retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner), vec![7]);
        assert_eq!(
            DELETED_PROGRAMS.with(|deleted| deleted.borrow().clone()),
            vec![7]
        );
        unsafe { delete_retired_multi_texture_programs(&gl, &second.retired_programs) };
        assert_eq!(
            DELETED_PROGRAMS.with(|deleted| deleted.borrow().clone()),
            vec![7, 7]
        );
    }

    #[test]
    fn replacing_or_clearing_the_cache_also_retires_programs() {
        let gl = mock_gl();
        let cache = MultiTextureStageProgramCache::default();
        cache
            .programs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert("stage".into(), program(&cache, 1));
        cache
            .programs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert("stage".into(), program(&cache, 2));
        assert_eq!(*cache.retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner), vec![1]);
        cache.programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        assert_eq!(*cache.retired_programs.lock().unwrap_or_else(std::sync::PoisonError::into_inner), vec![1, 2]);
        unsafe { delete_retired_multi_texture_programs(&gl, &cache.retired_programs) };
        assert_eq!(
            DELETED_PROGRAMS.with(|deleted| deleted.borrow().clone()),
            vec![1, 2]
        );
    }

    #[test]
    #[ignore = "requires a surfaceless EGL/OpenGL ES driver"]
    fn shader_reload_deletes_retired_programs_in_gl() {
        use smithay::backend::egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay};

        let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.unwrap();
        let context = EGLContext::new(&display).unwrap();
        let mut renderer = unsafe { GlesRenderer::new(context) }.unwrap();
        let stage = ShaderStage {
            shader: ShaderModule {
                // Guaranteed unreadable without creating or modifying any shader file.
                path: "/dev/null/shojiwm-shader-retry-test.frag".into(),
            },
            uniforms: Default::default(),
            textures: Default::default(),
        };

        for _ in 0..16 {
            let old = multi_texture_stage_program(&mut renderer, &stage).unwrap();
            assert!(Arc::ptr_eq(
                &old,
                &multi_texture_stage_program(&mut renderer, &stage).unwrap()
            ));
            reset_effect_error_reports();
            let replacement = multi_texture_stage_program(&mut renderer, &stage).unwrap();
            let old_id = old.program;
            // Keep the old draw reference alive until the replacement is allocated,
            // both to test deferred deletion and to prevent numeric GL-name reuse.
            assert_ne!(old_id, replacement.program);
            renderer
                .with_context(|gl| unsafe {
                    assert_eq!(gl.IsProgram(old_id), ffi::TRUE);
                    assert_eq!(gl.IsProgram(replacement.program), ffi::TRUE);
                })
                .unwrap();

            drop(old);
            let cached = multi_texture_stage_program(&mut renderer, &stage).unwrap();
            assert!(Arc::ptr_eq(&cached, &replacement));
            renderer
                .with_context(|gl| unsafe {
                    assert_eq!(gl.IsProgram(old_id), ffi::FALSE);
                    assert_eq!(gl.IsProgram(replacement.program), ffi::TRUE);
                })
                .unwrap();
        }
        FAILED_SHADERS.with(|failed| failed.borrow_mut().clear());
        REPORTED_EFFECT_ERRORS.with(|reported| reported.borrow_mut().clear());
        EFFECT_ERRORS_DIRTY.with(|dirty| dirty.set(false));
        STAND_IN_SHADER_USED.with(|used| used.set(false));
    }
}

#[cfg(test)]
mod effect_error_tests {
    use super::*;

    /// The failure of a shader the reloaded config no longer references must leave the overlay.
    /// The cache key is derived from the shader path, so after the config is fixed by pointing
    /// at another file the old key is never requested again.
    #[test]
    fn shader_failure_drops_off_the_overlay_after_a_reload_unless_it_recurs() {
        let record = |key: &str, message: &str| {
            FAILED_SHADERS.with(|failed| {
                failed.borrow_mut().insert(
                    key.to_owned(),
                    FailedShader {
                        stamp: None,
                        message: message.to_owned(),
                        confirmed: true,
                    },
                )
            });
            EFFECT_ERRORS_DIRTY.with(|dirty| dirty.set(true));
        };
        FAILED_SHADERS.with(|failed| failed.borrow_mut().clear());
        REPORTED_EFFECT_ERRORS.with(|reported| reported.borrow_mut().clear());

        record(
            "stage:/cfg/missing.frag",
            "shader /cfg/missing.frag could not be read",
        );
        assert_eq!(
            take_effect_error_update(),
            Some(Some(
                "shader /cfg/missing.frag could not be read".to_owned()
            ))
        );
        // Nothing changed: no update.
        assert_eq!(take_effect_error_update(), None);

        // Config reload. The fixed config never asks for that key again.
        reset_effect_error_reports();
        assert_eq!(take_effect_error_update(), Some(None));

        // Had the config still used it, the next request must rebuild instead of serving the
        // cached stand-in silently: an unconfirmed entry counts as outdated even though the
        // (still missing) file has the same stamp.
        assert!(shader_record_is_outdated(
            "stage:/cfg/missing.frag",
            "/cfg/missing.frag"
        ));
        assert!(FAILED_SHADERS.with(|failed| failed.borrow().is_empty()));

        // A confirmed failure whose file did not change keeps serving the stand-in.
        record(
            "stage:/cfg/missing.frag",
            "shader /cfg/missing.frag could not be read",
        );
        STAND_IN_SHADER_USED.with(|used| used.set(false));
        assert!(!shader_record_is_outdated(
            "stage:/cfg/missing.frag",
            "/cfg/missing.frag"
        ));
        assert!(STAND_IN_SHADER_USED.with(Cell::get));
        FAILED_SHADERS.with(|failed| failed.borrow_mut().clear());
    }

    /// Editing only a `.frag` file and reloading must rebuild a program that compiled fine;
    /// it was cached by path and served forever. Without a reload nothing is rechecked.
    #[test]
    fn built_shader_is_rebuilt_after_a_reload_when_its_file_changed() {
        let dir = std::env::temp_dir().join(format!("shoji-built-shader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("effect.frag");
        let path_str = path.to_str().unwrap();
        let key = format!("pixel:{path_str}");
        std::fs::write(
            &path,
            "vec4 shader_main(EffectContext e) { return vec4(0.0); }\n",
        )
        .unwrap();
        BUILT_SHADERS.with(|built| {
            built.borrow_mut().insert(
                key.clone(),
                BuiltShader {
                    stamp: shader_file_stamp(path_str),
                    verified: true,
                },
            )
        });

        // Unchanged file across a reload: keep the cached program.
        reset_effect_error_reports();
        assert!(!shader_record_is_outdated(&key, path_str));

        // Edited file (the length changes, so the stamp does even within one mtime tick).
        std::fs::write(
            &path,
            "vec4 shader_main(EffectContext e) { return vec4(1.0, 0.0, 0.0, 1.0); }\n",
        )
        .unwrap();
        // Not rechecked until a reload.
        assert!(!shader_record_is_outdated(&key, path_str));
        reset_effect_error_reports();
        assert!(shader_record_is_outdated(&key, path_str));
        assert!(BUILT_SHADERS.with(|built| !built.borrow().contains_key(&key)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod frame_rect_tests {
    use super::*;
    use crate::ssd::{EffectAlphaMode, EffectInvalidationPolicy, WindowSourceInclude};
    use smithay::backend::renderer::ExportMem;

    fn try_renderer() -> Option<GlesRenderer> {
        let gbm = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/dri/renderD128")
            .ok()
            .and_then(|fd| smithay::backend::allocator::gbm::GbmDevice::new(fd).ok())?;
        let egl = unsafe { smithay::backend::egl::EGLDisplay::new(gbm).ok()? };
        let context = smithay::backend::egl::EGLContext::new(&egl).ok()?;
        unsafe { GlesRenderer::new(context).ok() }
    }

    /// A shader stage sees the frame it belongs to, independently of its own texture: a
    /// subsurface effect captured over other bounds still lines up with its window.
    #[test]
    fn shader_stages_see_the_frame_rect() {
        let Some(mut renderer) = try_renderer() else {
            eprintln!("skipping: no render node");
            return;
        };
        let shader_path = std::env::temp_dir().join(format!(
            "shojiwm-frame-rect-test-{}.frag",
            std::process::id()
        ));
        std::fs::write(
            &shader_path,
            "vec4 shader_main(EffectContext effect) {\n\
             \x20   return vec4(effect_frame_uv(effect), 0.0, 1.0);\n\
             }\n",
        )
        .unwrap();
        let effect = CompiledEffect {
            input: EffectInput::WindowSource(WindowSourceInclude::Full),
            capture_padding: 0,
            invalidate: EffectInvalidationPolicy::Always,
            pipeline: vec![EffectStage::Shader(ShaderStage {
                shader: ShaderModule {
                    path: shader_path.to_string_lossy().into_owned(),
                },
                uniforms: Default::default(),
                textures: Default::default(),
            })],
            alpha: EffectAlphaMode::Preserve,
        };
        let size = (100, 50);
        let subject: GlesTexture = renderer
            .create_buffer(Fourcc::Abgr8888, size.into())
            .unwrap();
        let frame = Rectangle::<i32, Buffer>::new((20, 10).into(), (40, 20).into());
        let texture = apply_effect_pipeline_cached_for_key_with_captured_subject(
            &mut renderer,
            "frame-rect-test".into(),
            subject,
            None,
            size,
            None,
            Some(size),
            &effect,
            EffectFrame::plain(Some(frame), 1.0),
        );
        let _ = std::fs::remove_file(&shader_path);
        let texture = texture.unwrap();

        let mapping = renderer
            .copy_texture(
                &texture,
                Rectangle::from_size(size.into()),
                Fourcc::Abgr8888,
            )
            .unwrap();
        let bytes = renderer.map_texture(&mapping).unwrap().to_vec();
        let pixel = |x: i32, y: i32| {
            let offset = ((y * size.0 + x) * 4) as usize;
            (
                bytes[offset] as f32 / 255.0,
                bytes[offset + 1] as f32 / 255.0,
            )
        };
        let close = |value: f32, expected: f32| (value - expected).abs() < 0.04;
        // Pixel centres: frame-relative (x + 0.5) / 40, (y + 0.5) / 20.
        let (u, v) = pixel(40, 20);
        assert!(
            close(u, 20.5 / 40.0) && close(v, 10.5 / 20.0),
            "frame centre: {u} {v}"
        );
        let (u, v) = pixel(20, 10);
        assert!(
            close(u, 0.5 / 40.0) && close(v, 0.5 / 20.0),
            "frame origin: {u} {v}"
        );
        // Outside the frame the coordinates keep going (clamped by the 8-bit target).
        let (u, _) = pixel(5, 20);
        assert!(close(u, 0.0), "left of the frame: {u}");
        let (u, _) = pixel(90, 20);
        assert!(close(u, 1.0), "right of the frame: {u}");
    }

    /// The `*_phy_px` names and their former `*_px` aliases carry the same values.
    #[test]
    fn effect_context_keeps_the_former_px_names() {
        let Some(mut renderer) = try_renderer() else {
            eprintln!("skipping: no render node");
            return;
        };
        let shader_path = std::env::temp_dir().join(format!(
            "shojiwm-phy-px-alias-test-{}.frag",
            std::process::id()
        ));
        std::fs::write(
            &shader_path,
            "vec4 shader_main(EffectContext effect) {\n\
             \x20   return vec4(\n\
             \x20       effect.frame_rect_phy_px.z / 255.0,\n\
             \x20       effect.frame_rect_px.z / 255.0,\n\
             \x20       (effect_frame_phy_px(effect).x - effect_frame_px(effect).x) + 0.25,\n\
             \x20       1.0);\n\
             }\n",
        )
        .unwrap();
        let effect = CompiledEffect {
            input: EffectInput::WindowSource(WindowSourceInclude::Full),
            capture_padding: 0,
            invalidate: EffectInvalidationPolicy::Always,
            pipeline: vec![EffectStage::Shader(ShaderStage {
                shader: ShaderModule {
                    path: shader_path.to_string_lossy().into_owned(),
                },
                uniforms: Default::default(),
                textures: Default::default(),
            })],
            alpha: EffectAlphaMode::Preserve,
        };
        let size = (100, 50);
        let subject: GlesTexture = renderer
            .create_buffer(Fourcc::Abgr8888, size.into())
            .unwrap();
        let frame = Rectangle::<i32, Buffer>::new((20, 10).into(), (40, 20).into());
        let texture = apply_effect_pipeline_cached_for_key_with_captured_subject(
            &mut renderer,
            "phy-px-alias-test".into(),
            subject,
            None,
            size,
            None,
            Some(size),
            &effect,
            EffectFrame::plain(Some(frame), 1.0),
        );
        let _ = std::fs::remove_file(&shader_path);
        let texture = texture.unwrap();
        let mapping = renderer
            .copy_texture(
                &texture,
                Rectangle::from_size(size.into()),
                Fourcc::Abgr8888,
            )
            .unwrap();
        let bytes = renderer.map_texture(&mapping).unwrap().to_vec();
        let offset = ((20 * size.0 + 40) * 4) as usize;
        // The blue channel is the alias difference plus 0.25: a 0.5 offset would
        // be 127.5 once written to the 8-bit target, a rounding tie that GPUs
        // resolve differently (e.g. NVIDIA rounds it down to 127).
        assert_eq!(&bytes[offset..offset + 3], &[40, 40, 64], "aliases match");
    }

    fn run_frame_probe(source: &str, frame: EffectFrame) -> Option<Vec<u8>> {
        let mut renderer = try_renderer()?;
        let shader_path = std::env::temp_dir().join(format!(
            "shojiwm-frame-shape-test-{}-{}.frag",
            std::process::id(),
            source.len()
        ));
        std::fs::write(&shader_path, source).unwrap();
        let effect = CompiledEffect {
            input: EffectInput::WindowSource(WindowSourceInclude::Full),
            capture_padding: 0,
            invalidate: EffectInvalidationPolicy::Always,
            pipeline: vec![EffectStage::Shader(ShaderStage {
                shader: ShaderModule {
                    path: shader_path.to_string_lossy().into_owned(),
                },
                uniforms: Default::default(),
                textures: Default::default(),
            })],
            alpha: EffectAlphaMode::Preserve,
        };
        let size = (100, 50);
        let subject: GlesTexture = renderer
            .create_buffer(Fourcc::Abgr8888, size.into())
            .unwrap();
        let texture = apply_effect_pipeline_cached_for_key_with_captured_subject(
            &mut renderer,
            format!("frame-shape-test-{}", source.len()),
            subject,
            None,
            size,
            None,
            Some(size),
            &effect,
            frame,
        );
        let _ = std::fs::remove_file(&shader_path);
        let texture = texture.unwrap();
        let mapping = renderer
            .copy_texture(
                &texture,
                Rectangle::from_size(size.into()),
                Fourcc::Abgr8888,
            )
            .unwrap();
        Some(renderer.map_texture(&mapping).unwrap().to_vec())
    }

    fn probe_frame() -> EffectFrame {
        EffectFrame {
            rect: Some(Rectangle::new((20, 10).into(), (40, 20).into())),
            radius: [8.0, 8.0, 8.0, 8.0],
            border: [1.0, 3.0, 1.0, 1.0],
            clip: Some(EffectFrameClip {
                rect: [5.0, 0.0, 30.0, 20.0],
                radius: [4.0; 4],
            }),
            scale: 1.5,
        }
    }

    /// The frame's radius, border, clip and scale reach the shader in
    /// working-texture pixels (the clip translated by the frame origin).
    #[test]
    fn effect_context_carries_the_frame_shape() {
        let Some(bytes) = run_frame_probe(
            "vec4 shader_main(EffectContext effect) {\n\
             \x20   return vec4(\n\
             \x20       effect.frame_radius_phy_px.x / 255.0,\n\
             \x20       effect.frame_border_phy_px.y / 255.0,\n\
             \x20       effect.has_clip ? effect.clip_rect_phy_px.x / 255.0 : 0.0,\n\
             \x20       effect.scale / 4.0);\n\
             }\n",
            probe_frame(),
        ) else {
            eprintln!("skipping: no render node");
            return;
        };
        let offset = ((20 * 100 + 40) * 4) as usize;
        assert_eq!(
            &bytes[offset..offset + 3],
            &[8, 3, 25],
            "radius, border, clip x"
        );
        let scale = bytes[offset + 3] as f32 / 255.0 * 4.0;
        assert!((scale - 1.5).abs() < 0.02, "scale {scale}");
    }

    /// `effect_frame_coverage` cuts the frame's rounded corners and
    /// `effect_clip_coverage` follows the clip.
    #[test]
    fn effect_frame_and_clip_coverage_helpers() {
        let Some(bytes) = run_frame_probe(
            "vec4 shader_main(EffectContext effect) {\n\
             \x20   return vec4(effect_frame_coverage(effect), effect_clip_coverage(effect), 0.0, 1.0);\n\
             }\n",
            probe_frame(),
        ) else {
            eprintln!("skipping: no render node");
            return;
        };
        let pixel = |x: i32, y: i32| {
            let offset = ((y * 100 + x) * 4) as usize;
            (bytes[offset], bytes[offset + 1])
        };
        assert_eq!(pixel(40, 20), (255, 255), "frame centre is inside both");
        assert_eq!(pixel(20, 10).0, 0, "frame corner is cut by the 8px radius");
        assert_eq!(pixel(24, 20).0, 255, "frame edge away from the corner");
        assert_eq!(pixel(22, 20).1, 0, "left of the clip (x < 25)");
        assert_eq!(pixel(50, 20).1, 255, "inside the clip");
        assert_eq!(pixel(10, 20), (0, 0), "outside the frame");
    }

    /// Past a capture clamped at the output's edge, a whole-rect capture holds the pixel the
    /// clamped one's edge sampling would have given.
    #[test]
    fn a_capture_past_the_output_takes_its_edge_pixels() {
        let Some(mut renderer) = try_renderer() else {
            eprintln!("skipping: no render node");
            return;
        };
        let (w, h) = (7, 6);
        let captured = Rectangle::<i32, Buffer>::new((2, 1).into(), (3, 3).into());
        let inside = |x: i32, y: i32| [(x * 40) as u8, (y * 60) as u8, 200, 255];
        let mut rgba = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&match captured.contains((x, y)) {
                    true => inside(x, y),
                    false => [0, 0, 0, 0],
                });
            }
        }
        let texture = renderer
            .import_memory(&rgba, Fourcc::Abgr8888, (w, h).into(), false)
            .unwrap();
        renderer
            .with_context(|gl| unsafe {
                let (mut draw, mut read) = (0i32, 0i32);
                gl.GetIntegerv(ffi::DRAW_FRAMEBUFFER_BINDING, &mut draw as *mut _);
                gl.GetIntegerv(ffi::READ_FRAMEBUFFER_BINDING, &mut read as *mut _);
                extend_edges_past(gl, texture.tex_id(), (w, h).into(), captured);
                gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, read as u32);
                gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, draw as u32);
            })
            .unwrap();
        let mapping = renderer
            .copy_texture(&texture, Rectangle::from_size((w, h).into()), Fourcc::Abgr8888)
            .unwrap();
        let bytes = renderer.map_texture(&mapping).unwrap().to_vec();
        for y in 0..h {
            for x in 0..w {
                let at = ((y * w + x) * 4) as usize;
                let clamped = (x.clamp(2, 4), y.clamp(1, 3));
                assert_eq!(
                    bytes[at..at + 4],
                    inside(clamped.0, clamped.1),
                    "pixel ({x}, {y})"
                );
            }
        }
    }

    /// The blit that places an effect input on its canvas draws what a texture element rendered
    /// through an `OutputDamageTracker` drew there, the same way up.
    #[test]
    fn aligned_effect_input_matches_a_rendered_element() {
        let Some(mut renderer) = try_renderer() else {
            eprintln!("skipping: no render node");
            return;
        };
        // Top rows red, bottom rows blue, left column green.
        let (w, h) = (4, 4);
        let mut rgba = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(match (x, y) {
                    (0, _) => &[0, 255, 0, 255],
                    (_, 0..2) => &[255, 0, 0, 255],
                    _ => &[0, 0, 255, 255],
                });
            }
        }
        let source = renderer
            .import_memory(&rgba, Fourcc::Abgr8888, (w, h).into(), false)
            .unwrap();
        let canvas = (12, 10);
        let read = |renderer: &mut GlesRenderer, texture: &GlesTexture| {
            let mapping = renderer
                .copy_texture(texture, Rectangle::from_size(canvas.into()), Fourcc::Abgr8888)
                .unwrap();
            renderer.map_texture(&mapping).unwrap().to_vec()
        };
        // Placed as is (the blit), then in a content rect of another size (the element draw).
        for content in [
            Rectangle::new((3, 2).into(), (4, 4).into()),
            Rectangle::new((1, 1).into(), (8, 8).into()),
        ] {
            let aligned =
                align_effect_input_texture(&mut renderer, source.clone(), canvas, content, None)
                    .unwrap();
            let mut reference =
                Offscreen::<GlesTexture>::create_buffer(&mut renderer, Fourcc::Abgr8888, canvas.into())
                    .unwrap();
            let element = TextureRenderElement::from_static_texture(
                Id::new(),
                renderer.context_id(),
                Point::<f64, Physical>::from((content.loc.x as f64, content.loc.y as f64)),
                source.clone(),
                1,
                Transform::Normal,
                Some(1.0),
                None,
                Some((content.size.w, content.size.h).into()),
                None,
                Kind::Unspecified,
            );
            {
                let mut framebuffer = renderer.bind(&mut reference).unwrap();
                OutputDamageTracker::new(canvas, 1.0, Transform::Normal)
                    .render_output(&mut renderer, &mut framebuffer, 0, &[element], [0.0; 4])
                    .unwrap();
            }
            let (got, want) = (read(&mut renderer, &aligned), read(&mut renderer, &reference));
            let worst = got.iter().zip(&want).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
            assert_eq!(worst, 0, "content {content:?}");
        }
    }
}

#[cfg(test)]
mod kawase_plan_tests {
    use super::*;

    #[test]
    fn passes_walk_the_pyramid_down_then_back_up() {
        let (sizes, plan) = kawase_plan((2560, 1440), 2);
        assert_eq!(sizes, vec![(2560, 1440), (1280, 720), (640, 360)]);
        let steps: Vec<_> = plan
            .iter()
            .map(|pass| (pass.up, pass.from, pass.to))
            .collect();
        assert_eq!(
            steps,
            vec![(false, 0, 1), (false, 1, 2), (true, 2, 1), (true, 1, 0)]
        );
    }

    /// Hyprland's blur at `size` 8 against its full-size framebuffer
    /// (Kawase.cpp's halfpixel of 0.5 / (w / 2) down and 0.5 / (w * 2) up):
    /// a downsample's taps sit 8 texels out in the level it reads, an
    /// upsample's diagonal taps 2.
    #[test]
    fn taps_reach_as_far_as_hyprlands() {
        let radius = 8.0;
        for source in [(2560, 1440), (2560, 1600), (1601, 999)] {
            for passes in 1..=8 {
                let (sizes, plan) = kawase_plan(source, passes);
                for pass in plan {
                    let read = sizes[pass.from];
                    let reach = [
                        pass.half_pixel[0] * radius * read.0 as f32,
                        pass.half_pixel[1] * radius * read.1 as f32,
                    ];
                    let expected = if pass.up { radius / 4.0 } else { radius };
                    // An odd level halves to a little under half, so its taps
                    // land short of or past the even case by up to one texel
                    // of the smaller of the two levels.
                    let target = sizes[pass.to];
                    let smaller = read.0.min(read.1).min(target.0).min(target.1);
                    let slack = expected * 0.01f32.max(1.0 / smaller as f32);
                    assert!(
                        reach.iter().all(|r| (r - expected).abs() <= slack),
                        "{source:?} {passes} passes, {pass:?}: taps reach {reach:?} texels, Hyprland's {expected}"
                    );
                }
            }
        }
    }
}
