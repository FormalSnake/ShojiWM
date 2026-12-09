use cgmath::{ElementWise, Matrix3, Vector2, Vector3};
use smithay::{
    backend::renderer::{
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            surface::WaylandSurfaceRenderElement,
        },
        gles::{GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform},
};

use crate::backend::visual::{
    PreciseLogicalRect, SnappedLogicalRect, snapped_precise_logical_rect_for_element,
};
use crate::ssd::ContentClip;

#[derive(Debug, Clone, Copy, PartialEq)]
struct SampleUvCompensation {
    uv_tl: [f32; 2],
    uv_br: [f32; 2],
    adjusted_uv_br: [f32; 2],
    buffer_size: [f32; 2],
    snap_axes: [f32; 2],
    sampled_texels: [f32; 2],
    projected_pixels: [f32; 2],
    misalignment: [f32; 2],
    enabled: bool,
}

fn compute_sample_uv_compensation(
    src_loc: Vector2<f32>,
    src_size: Vector2<f32>,
    buffer_size: Vector2<f32>,
    sampled_pixels: Vector2<f32>,
    projected_pixels: Vector2<f32>,
) -> SampleUvCompensation {
    let safe_buffer = Vector2::new(buffer_size.x.max(1.0), buffer_size.y.max(1.0));
    let uv_tl = src_loc.div_element_wise(safe_buffer);
    let uv_br = (src_loc + src_size).div_element_wise(safe_buffer);
    let uv_range = uv_br - uv_tl;
    let misalignment = sampled_pixels - projected_pixels;
    let absolute_misalignment = Vector2::new(misalignment.x.abs(), misalignment.y.abs());
    let compensation_min = 0.5;
    let compensation_max = SAMPLE_UV_COMPENSATION_MAX_PX as f32;
    // Activate snap in both directions for small raster-grid rounding drift
    // (|misalignment| in [0.5, 2.0] px). Larger differences indicate
    // intentional scaling and must stay on bilinear.
    let snap_x = (absolute_misalignment.x >= compensation_min
        && absolute_misalignment.x <= compensation_max) as i32 as f32;
    let snap_y = (absolute_misalignment.y >= compensation_min
        && absolute_misalignment.y <= compensation_max) as i32 as f32;
    // Use SIGNED (projected - sampled), not absolute, so that the adjustment
    // goes the right way on each side:
    //   * projected > sampled (e.g. 1919 tx -> 1920 px): extend adjusted_uv_br
    //     past uv_br. Snap + clamp-to-edge repeats the last texel to fill the
    //     extra output column, closing the 1 px edge gap.
    //   * projected < sampled (e.g. 1000 tx -> 999 px): shrink adjusted_uv_br
    //     below uv_br. Each output pixel N then lands squarely on texel N and
    //     the extra source texel simply falls off the right edge — cleanly,
    //     without the middle-column drop that absolute misalignment caused
    //     and without the bilinear softness that skipping snap caused.
    let signed_effective = Vector2::new(
        if snap_x > 0.5 {
            projected_pixels.x - sampled_pixels.x
        } else {
            0.0
        },
        if snap_y > 0.5 {
            projected_pixels.y - sampled_pixels.y
        } else {
            0.0
        },
    );
    let safe_projected_pixels =
        Vector2::new(projected_pixels.x.max(1.0), projected_pixels.y.max(1.0));
    let adjusted_uv_br = uv_br
        + signed_effective
            .div_element_wise(safe_projected_pixels)
            .mul_element_wise(uv_range);
    let enabled = snap_x > 0.5 || snap_y > 0.5;

    SampleUvCompensation {
        uv_tl: [uv_tl.x, uv_tl.y],
        uv_br: [uv_br.x, uv_br.y],
        adjusted_uv_br: [adjusted_uv_br.x, adjusted_uv_br.y],
        buffer_size: [safe_buffer.x, safe_buffer.y],
        snap_axes: [snap_x, snap_y],
        sampled_texels: [sampled_pixels.x, sampled_pixels.y],
        projected_pixels: [projected_pixels.x, projected_pixels.y],
        misalignment: [misalignment.x, misalignment.y],
        enabled,
    }
}

const SAMPLE_UV_COMPENSATION_MAX_PX: i32 = 2;

fn inset_rect(rect: Rectangle<i32, Physical>, inset: i32) -> Option<Rectangle<i32, Physical>> {
    let width = rect.size.w - 2 * inset;
    let height = rect.size.h - 2 * inset;
    (width > 0 && height > 0).then(|| {
        Rectangle::new(
            Point::from((rect.loc.x + inset, rect.loc.y + inset)),
            (width, height).into(),
        )
    })
}

/// How far in from a surface's own opaque regions they still hold on the
/// clipped quad, or None when its pixels do not map onto the quad one to
/// one. At a fractional scale the slot the quad is unioned with rounds up to
/// 2 px past the surface's own geometry; the UV compensation then snaps
/// texel N onto pixel N and repeats the edge texel (see
/// `compute_sample_uv_compensation`), so a texel's opaque claim can land up
/// to that far from where the surface element put it.
fn opaque_inset(
    surface: Rectangle<i32, Physical>,
    quad: Rectangle<i32, Physical>,
    uv_compensation: bool,
) -> Option<i32> {
    let grown_w = quad.size.w - surface.size.w;
    let grown_h = quad.size.h - surface.size.h;
    if surface.loc != quad.loc
        || !(0..=SAMPLE_UV_COMPENSATION_MAX_PX).contains(&grown_w)
        || !(0..=SAMPLE_UV_COMPENSATION_MAX_PX).contains(&grown_h)
    {
        return None;
    }
    Some(if uv_compensation || grown_w > 0 || grown_h > 0 {
        SAMPLE_UV_COMPENSATION_MAX_PX
    } else {
        0
    })
}

/// Pixels, relative to the element's origin, that the clip shader leaves at
/// full coverage: the mask rect (and the slot rect when `rect_bounds`)
/// shrunk past the mask's anti-aliased edge, less a radius square at every
/// rounded corner. Mirrors `rounded_alpha` in `clipped_surface.frag`, which
/// works in logical units at `output_scale` with an edge band of half a
/// pixel at `clip_scale` on either side of the mask's outline.
fn clip_coverage_rects(
    slot: SnappedLogicalRect,
    mask: SnappedLogicalRect,
    corner_radius: [f32; 4],
    rect_bounds: bool,
    output_scale: f32,
    clip_scale: f32,
) -> Vec<Rectangle<i32, Physical>> {
    let scale = f64::from(output_scale.abs().max(0.0001));
    let band = 0.5 / f64::from(clip_scale.abs().max(0.0001)) * scale;
    let left = f64::from(mask.x) * scale;
    let top = f64::from(mask.y) * scale;
    let right = f64::from(mask.x + mask.width) * scale;
    let bottom = f64::from(mask.y + mask.height) * scale;

    let mut core = (
        (left + band).ceil(),
        (top + band).ceil(),
        (right - band).floor(),
        (bottom - band).floor(),
    );
    if rect_bounds {
        core.0 = core.0.max((f64::from(slot.x) * scale).ceil());
        core.1 = core.1.max((f64::from(slot.y) * scale).ceil());
        core.2 = core.2.min((f64::from(slot.x + slot.width) * scale).floor());
        core.3 = core
            .3
            .min((f64::from(slot.y + slot.height) * scale).floor());
    }
    if core.2 <= core.0 || core.3 <= core.1 {
        return Vec::new();
    }
    let rect = |x0: f64, y0: f64, x1: f64, y1: f64| {
        Rectangle::<i32, Physical>::from_extremities((x0 as i32, y0 as i32), (x1 as i32, y1 as i32))
    };
    let core = rect(core.0, core.1, core.2, core.3);

    // `corner_radius` is top-left, top-right, bottom-right, bottom-left, as
    // the shader picks it per quadrant.
    let reach = |radius: f32| f64::from(radius.max(0.0)) * scale + band;
    let mut corners = Vec::with_capacity(4);
    let [top_left, top_right, bottom_right, bottom_left] = corner_radius;
    if top_left > 0.0 {
        let r = reach(top_left);
        corners.push(rect(
            left.floor(),
            top.floor(),
            (left + r).ceil(),
            (top + r).ceil(),
        ));
    }
    if top_right > 0.0 {
        let r = reach(top_right);
        corners.push(rect(
            (right - r).floor(),
            top.floor(),
            right.ceil(),
            (top + r).ceil(),
        ));
    }
    if bottom_right > 0.0 {
        let r = reach(bottom_right);
        corners.push(rect(
            (right - r).floor(),
            (bottom - r).floor(),
            right.ceil(),
            bottom.ceil(),
        ));
    }
    if bottom_left > 0.0 {
        let r = reach(bottom_left);
        corners.push(rect(
            left.floor(),
            (bottom - r).floor(),
            (left + r).ceil(),
            bottom.ceil(),
        ));
    }
    Rectangle::subtract_rects_many([core], corners)
}

fn union_physical_rect(
    a: Rectangle<i32, Physical>,
    b: Rectangle<i32, Physical>,
) -> Rectangle<i32, Physical> {
    let left = a.loc.x.min(b.loc.x);
    let top = a.loc.y.min(b.loc.y);
    let right = (a.loc.x + a.size.w).max(b.loc.x + b.size.w);
    let bottom = (a.loc.y + a.size.h).max(b.loc.y + b.size.h);
    Rectangle::new(
        Point::from((left, top)),
        ((right - left).max(0), (bottom - top).max(0)).into(),
    )
}

fn snapped_physical_rect_in_element_space(
    rect: Rectangle<i32, Physical>,
    element_geometry: Rectangle<i32, Physical>,
    output_scale: Scale<f64>,
) -> SnappedLogicalRect {
    let scale_x = output_scale.x.abs().max(0.0001) as f32;
    let scale_y = output_scale.y.abs().max(0.0001) as f32;
    SnappedLogicalRect {
        x: (rect.loc.x - element_geometry.loc.x) as f32 / scale_x,
        y: (rect.loc.y - element_geometry.loc.y) as f32 / scale_y,
        width: rect.size.w.max(0) as f32 / scale_x,
        height: rect.size.h.max(0) as f32 / scale_y,
    }
}

#[derive(Debug)]
enum ClippedSurfaceInner {
    Mapped(WaylandSurfaceRenderElement<GlesRenderer>),
}

#[derive(Debug)]
pub struct ClippedSurfaceElement {
    inner: ClippedSurfaceInner,
    geometry: Rectangle<i32, Physical>,
    program: GlesTexProgram,
    debug_label: Option<String>,
    slot_rect: SnappedLogicalRect,
    mask_rect: SnappedLogicalRect,
    corner_radius: [f32; 4],
    rect_bounds_enabled: f32,
    output_scale: f32,
    clip_scale: f32,
    sample_uv_tl: [f32; 2],
    sample_uv_br: [f32; 2],
    adjusted_sample_uv_br: [f32; 2],
    sample_buffer_size: [f32; 2],
    sample_uv_snap_axes: [f32; 2],
    sample_uv_compensation_enabled: f32,
    /// Cleared for an `opaqueRegion: "ignore"` surface policy and under a
    /// visual transform, where the clip's coverage no longer lands on the
    /// pixels `clip_coverage_rects` computes.
    trust_opaque_regions: bool,
    /// Per-surface color management, resolved once at element construction.
    /// `src_transfer == 0.0` is the untagged fast path and makes the shader
    /// skip the conversion entirely, so nothing changes for sRGB clients.
    color: SurfaceColor,
}

/// The shader's color-management uniforms for one surface.
#[derive(Debug, Clone, Copy)]
struct SurfaceColor {
    /// See [`COLOR_UNIFORM_NAMES`] for the layout.
    scalars: [f32; COLOR_UNIFORM_NAMES.len()],
    /// Content primaries -> sRGB-relative compositing values, column-major.
    src_to_compositing: [f32; 9],
}

#[derive(Debug)]
struct ClippedSurfaceProgram(GlesTexProgram);

/// The shader's color-management uniforms, in the order `color_uniforms`
/// returns them.
const COLOR_UNIFORM_NAMES: [&str; 7] = [
    "src_transfer",
    "src_ref_nits",
    "src_pq_lo",
    "src_pq_hi",
    "dst_pq_hi",
    "dst_headroom",
    "encode_gamma",
];

/// The shader's color-management uniforms for a surface's image description,
/// converted for the output being rendered (`crate::color::render_color_target`);
/// see [`COLOR_UNIFORM_NAMES`]. `src_transfer == 0.0` is the passthrough
/// (untagged, or sRGB in sRGB primaries).
fn color_uniforms(image_description: Option<crate::color::ImageDescription>) -> SurfaceColor {
    let target = crate::color::render_color_target();
    // The encode shows compositing values in `RenderColorTarget::primaries`:
    // exact sRGB, or stretched over the panel's native gamut, a choice made
    // for SDR. Tagged SDR goes in as sRGB-relative values so that stretch
    // reaches it as it reaches untagged windows: Chrome hands over even its
    // SDR UI as PQ/BT.2020 at SDR levels on an HDR output, and converted
    // exactly it looked duller than every untagged window next to it. Content
    // that claims levels past SDR white (`exceeds_sdr`, what auto HDR switches
    // on) was graded in its own primaries, and stretching those is a colour
    // error, so it goes in exactly, into the primaries the encode shows. The
    // choice is per surface: a per-pixel guess at "SDR-looking" pixels cannot
    // tell UI from video midtones and bands at its threshold.
    let src_to_compositing = |description: &crate::color::ImageDescription| {
        let into = if description.exceeds_sdr() {
            target.primaries
        } else {
            crate::color::primaries::SRGB
        };
        crate::color::colorimetry::to_gl_mat3(
            &crate::color::colorimetry::chromaticity_conversion_matrix(
                description.primaries.chromaticities(),
                into,
            ),
        )
    };
    match image_description {
        Some(description) => {
            let transfer = match description.tf {
                // sRGB in sRGB primaries is what untagged content is, so it
                // shares the untagged path — including being taken to be in
                // the compositing primaries. In a wider gamut it still needs
                // the matrix, so it takes the decode-only branch.
                crate::color::TransferCharacteristics::Srgb
                    if description.primaries == crate::color::ColorPrimaries::Srgb =>
                {
                    0.0
                }
                crate::color::TransferCharacteristics::Srgb => 3.0,
                crate::color::TransferCharacteristics::St2084Pq => 1.0,
                crate::color::TransferCharacteristics::ExtLinear => 2.0,
            };
            let luminances = description.effective_luminances();
            // MaxCLL, or the declared maximum when it is missing or 0
            // ("unknown"); see `ImageDescription::content_peak_nits`.
            let max_nits = description.content_peak_nits();
            // BT.2390 operates on PQ signals, so encode the knee here
            // rather than paying four pow() calls per fragment for values
            // that are constant across the surface.
            let to_pq = |nits: f32| crate::color::colorimetry::pq_inverse_eotf(nits as f64) as f32;
            SurfaceColor {
                scalars: [
                    transfer,
                    luminances.reference,
                    to_pq(luminances.min),
                    to_pq(max_nits),
                    // The content's reference white lands on compositing-space
                    // 1.0, so the target peak is that white times the headroom.
                    to_pq(luminances.reference * target.headroom),
                    target.headroom,
                    target.encode_gamma,
                ],
                src_to_compositing: src_to_compositing(&description),
            }
        }
        None => SurfaceColor {
            scalars: [
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                target.headroom,
                target.encode_gamma,
            ],
            src_to_compositing: src_to_compositing(&crate::color::ImageDescription::SRGB),
        },
    }
}

/// Whether content with this description needs converting into the
/// compositing space, i.e. is anything but untagged or plain sRGB.
pub fn needs_color_conversion(image_description: Option<crate::color::ImageDescription>) -> bool {
    color_uniforms(image_description).scalars[0] != 0.0
}

fn clipped_uniforms_debug_enabled() -> bool {
    std::env::var_os("SHOJI_CLIPPED_UNIFORMS_DEBUG")
        .is_some_and(|value| value != "0" && !value.is_empty())
        || std::env::var_os("SHOJI_GAP_DEBUG")
            .is_some_and(|value| value != "0" && !value.is_empty())
}

impl ClippedSurfaceElement {
    fn align_mask_shared_edges_to_slot(
        mut mask_rect: SnappedLogicalRect,
        mask_rect_precise: PreciseLogicalRect,
        slot_rect: SnappedLogicalRect,
        slot_rect_precise: PreciseLogicalRect,
        output_scale: Scale<f64>,
    ) -> SnappedLogicalRect {
        let epsilon_x = (1.0 / output_scale.x.abs().max(0.0001)) as f32;
        let epsilon_y = (1.0 / output_scale.y.abs().max(0.0001)) as f32;

        let shares_left = (mask_rect_precise.x - slot_rect_precise.x).abs() <= epsilon_x;
        let shares_top = (mask_rect_precise.y - slot_rect_precise.y).abs() <= epsilon_y;
        let shares_right = ((mask_rect_precise.x + mask_rect_precise.width)
            - (slot_rect_precise.x + slot_rect_precise.width))
            .abs()
            <= epsilon_x;
        let shares_bottom = ((mask_rect_precise.y + mask_rect_precise.height)
            - (slot_rect_precise.y + slot_rect_precise.height))
            .abs()
            <= epsilon_y;

        if shares_left {
            mask_rect.x = slot_rect.x;
        }
        if shares_top {
            mask_rect.y = slot_rect.y;
        }
        if shares_right {
            let slot_right = slot_rect.x + slot_rect.width;
            mask_rect.width = (slot_right - mask_rect.x).max(0.0);
        }
        if shares_bottom {
            let slot_bottom = slot_rect.y + slot_rect.height;
            mask_rect.height = (slot_bottom - mask_rect.y).max(0.0);
        }

        mask_rect
    }

    fn program(renderer: &mut GlesRenderer) -> Result<GlesTexProgram, GlesError> {
        if renderer
            .egl_context()
            .user_data()
            .get::<ClippedSurfaceProgram>()
            .is_none()
        {
            let compiled = ClippedSurfaceProgram(renderer.compile_custom_texture_shader(
                include_str!("clipped_surface.frag"),
                &[
                    UniformName::new(
                        "clip_scale",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "slot_origin",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "slot_size",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "mask_origin",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "mask_size",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "corner_radius",
                        smithay::backend::renderer::gles::UniformType::_4f,
                    ),
                    UniformName::new(
                        "rect_bounds_enabled",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "input_to_local",
                        smithay::backend::renderer::gles::UniformType::Matrix3x3,
                    ),
                    UniformName::new(
                        "sample_uv_tl",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_uv_br",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "adjusted_sample_uv_br",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_buffer_size",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_uv_snap_axes",
                        smithay::backend::renderer::gles::UniformType::_2f,
                    ),
                    UniformName::new(
                        "sample_uv_compensation_enabled",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "src_transfer",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "src_to_compositing",
                        smithay::backend::renderer::gles::UniformType::Matrix3x3,
                    ),
                    UniformName::new(
                        "src_ref_nits",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "src_pq_lo",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "src_pq_hi",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "dst_pq_hi",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "dst_headroom",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                    UniformName::new(
                        "encode_gamma",
                        smithay::backend::renderer::gles::UniformType::_1f,
                    ),
                ],
            )?);
            renderer
                .egl_context()
                .user_data()
                .insert_if_missing(|| compiled);
        }

        Ok(renderer
            .egl_context()
            .user_data()
            .get::<ClippedSurfaceProgram>()
            .expect("clipped surface shader should be cached")
            .0
            .clone())
    }

    pub fn new(
        renderer: &mut GlesRenderer,
        inner: WaylandSurfaceRenderElement<GlesRenderer>,
        output_scale: Scale<f64>,
        clip_scale: Scale<f64>,
        output_origin: Point<i32, Logical>,
        clip: ContentClip,
        forced_geometry: Option<Rectangle<i32, Physical>>,
        debug_label: Option<String>,
        image_description: Option<crate::color::ImageDescription>,
    ) -> Result<Self, GlesError> {
        let program = Self::program(renderer)?;

        let element_geometry = inner.geometry(output_scale);
        // ContentClip callers pass forced_geometry when the compositor has an explicit
        // destination rectangle for the client slot. Draw the union of the actual surface
        // geometry and the forced slot geometry:
        //
        // - if the client is smaller than the slot, the quad expands to cover the missing edge;
        // - if the client is larger than the slot, the quad stays large and the shader clips it.
        //
        // Using forced_geometry directly would scale a stale, too-large client buffer down
        // instead of cropping it during fast TS-managed rect shrink.
        let render_geometry = forced_geometry
            .map(|forced| union_physical_rect(element_geometry, forced))
            .unwrap_or(element_geometry);
        let output_scale_x = output_scale.x.abs().max(0.0001) as f32;
        let output_scale_y = output_scale.y.abs().max(0.0001) as f32;
        // render_geometry.loc is in output-local physical coordinates.
        // clip.rect_precise is in global logical coordinates (derived from the decoration layout
        // which uses space.element_location as origin).
        // To subtract them correctly we must work in the same coordinate space.
        // Adding output_origin converts the output-local logical position to global logical,
        // so that (clip.x - element_rect_precise.x) gives the element-relative clip offset
        // on any output, not just on the primary output whose origin is (0, 0).
        let element_rect_precise = PreciseLogicalRect {
            x: render_geometry.loc.x as f32 / output_scale_x + output_origin.x as f32,
            y: render_geometry.loc.y as f32 / output_scale_y + output_origin.y as f32,
            width: render_geometry.size.w as f32 / output_scale_x,
            height: render_geometry.size.h as f32 / output_scale_y,
        };
        // element_rect_logical uses only width/height (size, not position), so it is not
        // affected by the global/output-local distinction.
        let element_rect_logical = SnappedLogicalRect {
            x: 0.0,
            y: 0.0,
            width: element_rect_precise.width,
            height: element_rect_precise.height,
        };
        let local_clip = Rectangle::new(
            Point::from((
                (clip.rect_precise.x - element_rect_precise.x).round() as i32,
                (clip.rect_precise.y - element_rect_precise.y).round() as i32,
            )),
            clip.rect.size,
        );
        let mut snapped_slot_rect = forced_geometry
            .map(|forced| {
                snapped_physical_rect_in_element_space(forced, render_geometry, output_scale)
            })
            .unwrap_or_else(|| {
                snapped_precise_logical_rect_for_element(
                    clip.rect_precise,
                    element_rect_precise,
                    output_origin,
                    output_scale,
                )
            });
        let snap_rect_with_output_origin = snapped_slot_rect;
        let clip_size_delta_px = (
            ((snapped_slot_rect.width - element_rect_logical.width) * output_scale_x).abs(),
            ((snapped_slot_rect.height - element_rect_logical.height) * output_scale_y).abs(),
        );
        // Only collapse exact matches back to the full draw quad. For forced
        // slots we derive the clip from the physical destination rectangle
        // above, so a 1 px mismatch is a real crop/extend request rather than
        // rounding noise. Expanding it back to the surface is what made
        // forceRectSize leak or leave a moving 1 px seam near client min-size.
        let allowed_clip_delta_px = 0.01;
        if clip_size_delta_px.0 <= allowed_clip_delta_px
            && clip_size_delta_px.1 <= allowed_clip_delta_px
        {
            snapped_slot_rect.x = element_rect_logical.x; // = 0.0: clip starts at element origin
            snapped_slot_rect.y = element_rect_logical.y; // = 0.0
            snapped_slot_rect.width = element_rect_logical.width;
            snapped_slot_rect.height = element_rect_logical.height;
        }
        let snapped_mask_rect = if forced_geometry.is_some() {
            // The slot above is anchored on the root-relative physical
            // geometry, which is independent of the window's global position.
            // Derive the mask from the slot plus the physically rounded
            // mask-to-slot edge deltas so the mask inherits that anchoring.
            // Snapping the mask in output-global space instead (the branch
            // below) makes it flip by ±1px with the window's position phase
            // at fractional scales, so the corner mask trembles against the
            // window while it moves.
            let elem_w_px = (element_rect_precise.width * output_scale_x)
                .round()
                .max(1.0);
            let elem_h_px = (element_rect_precise.height * output_scale_y)
                .round()
                .max(1.0);
            let logical_per_px_x = element_rect_precise.width.max(0.0001) / elem_w_px;
            let logical_per_px_y = element_rect_precise.height.max(0.0001) / elem_h_px;
            let left_px =
                ((clip.mask_rect_precise.x - clip.rect_precise.x) * output_scale_x).round();
            let top_px =
                ((clip.mask_rect_precise.y - clip.rect_precise.y) * output_scale_y).round();
            let right_px = (((clip.mask_rect_precise.x + clip.mask_rect_precise.width)
                - (clip.rect_precise.x + clip.rect_precise.width))
                * output_scale_x)
                .round();
            let bottom_px = (((clip.mask_rect_precise.y + clip.mask_rect_precise.height)
                - (clip.rect_precise.y + clip.rect_precise.height))
                * output_scale_y)
                .round();
            SnappedLogicalRect {
                x: snapped_slot_rect.x + left_px * logical_per_px_x,
                y: snapped_slot_rect.y + top_px * logical_per_px_y,
                width: (snapped_slot_rect.width + (right_px - left_px) * logical_per_px_x).max(0.0),
                height: (snapped_slot_rect.height + (bottom_px - top_px) * logical_per_px_y)
                    .max(0.0),
            }
        } else {
            Self::align_mask_shared_edges_to_slot(
                snapped_precise_logical_rect_for_element(
                    clip.mask_rect_precise,
                    element_rect_precise,
                    output_origin,
                    output_scale,
                ),
                clip.mask_rect_precise,
                snapped_slot_rect,
                clip.rect_precise,
                output_scale,
            )
        };
        let physical_left = (snapped_slot_rect.x * output_scale_x).round() as i32;
        let physical_top = (snapped_slot_rect.y * output_scale_y).round() as i32;
        let physical_right =
            ((snapped_slot_rect.x + snapped_slot_rect.width) * output_scale_x).round() as i32;
        let physical_bottom =
            ((snapped_slot_rect.y + snapped_slot_rect.height) * output_scale_y).round() as i32;
        let physical_clip: Rectangle<i32, Physical> = Rectangle::new(
            Point::from((physical_left, physical_top)),
            (
                (physical_right - physical_left).max(0),
                (physical_bottom - physical_top).max(0),
            )
                .into(),
        );
        let buffer_size = inner.buffer_size();
        let buffer_size = Vector2::new(buffer_size.w as f32, buffer_size.h as f32);
        let view = inner.view();
        let src_loc = Vector2::new(view.src.loc.x as f32, view.src.loc.y as f32);
        let src_size = Vector2::new(view.src.size.w as f32, view.src.size.h as f32);
        let sampled_pixels = if src_size.x > 0.0 && src_size.y > 0.0 {
            src_size
        } else {
            Vector2::new(
                element_geometry.size.w as f32,
                element_geometry.size.h as f32,
            )
        };
        let view_dst_pixels = Vector2::new(
            view.dst.w.max(0) as f32 * output_scale_x,
            view.dst.h.max(0) as f32 * output_scale_y,
        );
        // Use the actual draw-quad size as the projection target. When
        // forced_geometry expands the quad by 1 px beyond the viewport
        // destination, the UV compensation must account for that extra pixel;
        // otherwise the texture is bilinearly stretched to fill the larger
        // quad and the surface appears blurry.
        let projected_pixels =
            Vector2::new(render_geometry.size.w as f32, render_geometry.size.h as f32);
        let sample_uv_compensation = compute_sample_uv_compensation(
            src_loc,
            src_size,
            buffer_size,
            sampled_pixels,
            projected_pixels,
        );
        if crate::env_flag!("SHOJI_GAP_DEBUG") {
            tracing::info!(
                debug_label = ?debug_label,
                output_origin = ?output_origin,
                output_scale = ?output_scale,
                clip_scale = ?clip_scale,
                raw_geometry_output = ?element_geometry,
                raw_geometry_clip = ?inner.geometry(clip_scale),
                raw_src = ?inner.src(),
                raw_buffer_size = ?inner.buffer_size(),
                raw_view = ?inner.view(),
                raw_transform = ?inner.transform(),
                clip = ?clip,
                aligned_clip_rect_precise = ?snapped_slot_rect,
                aligned_clip_rect = ?snapped_slot_rect,
                aligned_clip_rect_output_origin = ?snap_rect_with_output_origin,
                aligned_mask_rect = ?snapped_mask_rect,
                element_rect_logical = ?element_rect_logical,
                slot_rect_precise = ?clip.rect_precise,
                mask_rect_precise = ?clip.mask_rect_precise,
                clip_size_delta_px = ?clip_size_delta_px,
                forced_geometry = ?forced_geometry,
                view_dst_pixels = ?view_dst_pixels,
                projected_pixels = ?projected_pixels,
                sample_uv_compensation = ?sample_uv_compensation,
                render_geometry = ?render_geometry,
                "gap debug clipped surface raw element"
            );
        }

        // Avoid CropRenderElement here.
        //
        // In the SSD client-slot path we observed CropRenderElement intersecting the
        // client geometry one pixel narrower than the intended clip rect, which in
        // turn shifted the source region by one pixel and produced the visible gap on
        // the right edge. Keeping clipping in the shader preserves the original
        // surface geometry and lets the rounded-rect clip operate on the same snapped
        // coordinates as the decoration pass.
        let inner = ClippedSurfaceInner::Mapped(inner);

        if crate::env_flag!("SHOJI_GAP_DEBUG") {
            match &inner {
                ClippedSurfaceInner::Mapped(mapped) => {
                    tracing::info!(
                        local_clip = ?local_clip,
                        physical_clip = ?physical_clip,
                        render_geometry = ?render_geometry,
                        output_origin = ?output_origin,
                        output_scale = ?output_scale,
                        clip_scale = ?clip_scale,
                        mapped_geometry = ?mapped.geometry(output_scale),
                        element_geometry = ?render_geometry,
                        mapped_src = ?mapped.src(),
                        slot_rect = ?clip.rect,
                        slot_rect_precise = ?clip.rect_precise,
                        mask_rect = ?clip.mask_rect,
                        mask_rect_precise = ?clip.mask_rect_precise,
                        corner_radius = ?clip.corner_radii_precise,
                        "gap debug clipped surface mapped crop"
                    );
                }
            }
        }

        // Resolve the surface's color-management tag into shader uniforms once,
        // here, rather than per-fragment. `src_transfer == 0.0` is the untagged
        // path and makes the shader skip the conversion, so sRGB clients are
        // byte-identical to before.
        let color = color_uniforms(image_description);

        Ok(Self {
            inner,
            geometry: render_geometry,
            program,
            debug_label,
            slot_rect: snapped_slot_rect,
            mask_rect: snapped_mask_rect,
            corner_radius: {
                let scale_x = clip_scale.x.abs().max(0.0001) as f32;
                clip.corner_radii_precise
                    .map(|radius| ((radius * scale_x).round() / scale_x).max(0.0))
            },
            rect_bounds_enabled: 1.0,
            output_scale: output_scale.x as f32,
            clip_scale: clip_scale.x as f32,
            sample_uv_tl: sample_uv_compensation.uv_tl,
            sample_uv_br: sample_uv_compensation.uv_br,
            adjusted_sample_uv_br: sample_uv_compensation.adjusted_uv_br,
            sample_buffer_size: sample_uv_compensation.buffer_size,
            sample_uv_snap_axes: sample_uv_compensation.snap_axes,
            sample_uv_compensation_enabled: if sample_uv_compensation.enabled {
                1.0
            } else {
                0.0
            },
            trust_opaque_regions: true,
            color,
        })
    }

    /// The color-management conversion alone, for a tagged surface that is not
    /// clipped: an untransformed root surface with no ancestor clip, or a
    /// subsurface. Nothing is cropped — the slot and mask cover the whole
    /// element with square corners — so it draws like the raw surface element
    /// apart from the conversion.
    pub fn color_only(
        renderer: &mut GlesRenderer,
        inner: WaylandSurfaceRenderElement<GlesRenderer>,
        output_scale: Scale<f64>,
        image_description: crate::color::ImageDescription,
    ) -> Result<Self, GlesError> {
        let program = Self::program(renderer)?;
        let geometry = inner.geometry(output_scale);
        let output_scale = output_scale.x.abs().max(0.0001) as f32;
        let whole_element = SnappedLogicalRect {
            x: 0.0,
            y: 0.0,
            width: geometry.size.w as f32 / output_scale,
            height: geometry.size.h as f32 / output_scale,
        };
        let color = color_uniforms(Some(image_description));
        Ok(Self {
            inner: ClippedSurfaceInner::Mapped(inner),
            geometry,
            program,
            debug_label: None,
            slot_rect: whole_element,
            mask_rect: whole_element,
            corner_radius: [0.0; 4],
            rect_bounds_enabled: 0.0,
            output_scale,
            clip_scale: output_scale,
            sample_uv_tl: [0.0; 2],
            sample_uv_br: [1.0; 2],
            adjusted_sample_uv_br: [1.0; 2],
            sample_buffer_size: [1.0; 2],
            sample_uv_snap_axes: [0.0; 2],
            sample_uv_compensation_enabled: 0.0,
            trust_opaque_regions: true,
            color,
        })
    }

    pub fn without_opaque_regions(mut self) -> Self {
        self.trust_opaque_regions = false;
        self
    }

    pub fn debug_label(&self) -> Option<&str> {
        self.debug_label.as_deref()
    }

    fn uniforms(&self) -> Vec<Uniform<'static>> {
        let (slot_origin, slot_size, mask_origin, mask_size, corner_radius, input_to_local_array) =
            match &self.inner {
                ClippedSurfaceInner::Mapped(inner) => {
                    let element_geometry = self.geometry;
                    let element_size = Vector2::new(
                        element_geometry.size.w as f32 / self.output_scale.max(0.0001),
                        element_geometry.size.h as f32 / self.output_scale.max(0.0001),
                    );

                    let slot_origin = Vector2::new(self.slot_rect.x, self.slot_rect.y);
                    let slot_size = Vector2::new(self.slot_rect.width, self.slot_rect.height);
                    let mask_origin = Vector2::new(self.mask_rect.x, self.mask_rect.y);
                    let mask_size = Vector2::new(self.mask_rect.width, self.mask_rect.height);

                    let buffer_size = inner.buffer_size();
                    let buffer_size = Vector2::new(buffer_size.w as f32, buffer_size.h as f32);

                    let view = inner.view();
                    let src_loc = Vector2::new(view.src.loc.x as f32, view.src.loc.y as f32);
                    let src_size = Vector2::new(view.src.size.w as f32, view.src.size.h as f32);

                    let transform = match inner.transform() {
                        Transform::_90 => Transform::_270,
                        Transform::_270 => Transform::_90,
                        other => other,
                    };

                    // smithay's Transform::matrix() returns a glam Affine2 since
                    // the cgmath -> glam migration; expand it back into the 3x3
                    // homogeneous cgmath matrix this clip pipeline works in.
                    let tm = transform.matrix();
                    let transform_matrix = Matrix3::from_translation(Vector2::new(0.5, 0.5))
                        * Matrix3::from_cols(
                            Vector3::new(tm.x_axis.x, tm.x_axis.y, 0.0),
                            Vector3::new(tm.y_axis.x, tm.y_axis.y, 0.0),
                            Vector3::new(tm.z_axis.x, tm.z_axis.y, 1.0),
                        )
                        * Matrix3::from_translation(Vector2::new(-0.5, -0.5));

                    let input_to_local = transform_matrix
                        * Matrix3::from_nonuniform_scale(element_size.x, element_size.y)
                        * Matrix3::from_nonuniform_scale(
                            buffer_size.x / src_size.x,
                            buffer_size.y / src_size.y,
                        )
                        * Matrix3::from_translation(-src_loc.div_element_wise(buffer_size));

                    (
                        slot_origin,
                        slot_size,
                        mask_origin,
                        mask_size,
                        self.corner_radius,
                        [
                            input_to_local.x.x,
                            input_to_local.x.y,
                            input_to_local.x.z,
                            input_to_local.y.x,
                            input_to_local.y.y,
                            input_to_local.y.z,
                            input_to_local.z.x,
                            input_to_local.z.y,
                            input_to_local.z.z,
                        ],
                    )
                }
            };

        if clipped_uniforms_debug_enabled() {
            let map_uv = |u: f32, v: f32| {
                let mapped = Matrix3::from_cols(
                    Vector3::new(
                        input_to_local_array[0],
                        input_to_local_array[1],
                        input_to_local_array[2],
                    ),
                    Vector3::new(
                        input_to_local_array[3],
                        input_to_local_array[4],
                        input_to_local_array[5],
                    ),
                    Vector3::new(
                        input_to_local_array[6],
                        input_to_local_array[7],
                        input_to_local_array[8],
                    ),
                ) * Vector3::new(u, v, 1.0);

                [mapped.x, mapped.y]
            };

            tracing::info!(
                debug_label = self.debug_label(),
                geometry = ?self.geometry,
                slot_rect = ?self.slot_rect,
                slot_origin = ?[slot_origin.x, slot_origin.y],
                slot_size = ?[slot_size.x, slot_size.y],
                mask_rect = ?self.mask_rect,
                mask_origin = ?[mask_origin.x, mask_origin.y],
                mask_size = ?[mask_size.x, mask_size.y],
                corner_radius = ?corner_radius,
                input_to_local = ?input_to_local_array,
                sample_uv_tl = ?self.sample_uv_tl,
                sample_uv_br = ?self.sample_uv_br,
                adjusted_sample_uv_br = ?self.adjusted_sample_uv_br,
                sample_buffer_size = ?self.sample_buffer_size,
                sample_uv_snap_axes = ?self.sample_uv_snap_axes,
                sample_uv_compensation_enabled = self.sample_uv_compensation_enabled,
                clip_coords_at_uv_00 = ?map_uv(0.0, 0.0),
                clip_coords_at_uv_10 = ?map_uv(1.0, 0.0),
                clip_coords_at_uv_01 = ?map_uv(0.0, 1.0),
                clip_coords_at_uv_11 = ?map_uv(1.0, 1.0),
                "clipped surface uniforms"
            );
        }

        vec![
            Uniform::new("clip_scale", self.clip_scale),
            Uniform::new("slot_origin", [slot_origin.x, slot_origin.y]),
            Uniform::new("slot_size", [slot_size.x, slot_size.y]),
            Uniform::new("mask_origin", [mask_origin.x, mask_origin.y]),
            Uniform::new("mask_size", [mask_size.x, mask_size.y]),
            Uniform::new("corner_radius", corner_radius),
            Uniform::new("rect_bounds_enabled", self.rect_bounds_enabled),
            Uniform::new(
                "input_to_local",
                smithay::backend::renderer::gles::UniformValue::Matrix3x3 {
                    matrices: vec![input_to_local_array],
                    transpose: false,
                },
            ),
            Uniform::new("sample_uv_tl", self.sample_uv_tl),
            Uniform::new("sample_uv_br", self.sample_uv_br),
            Uniform::new("adjusted_sample_uv_br", self.adjusted_sample_uv_br),
            Uniform::new("sample_buffer_size", self.sample_buffer_size),
            Uniform::new("sample_uv_snap_axes", self.sample_uv_snap_axes),
            Uniform::new(
                "sample_uv_compensation_enabled",
                self.sample_uv_compensation_enabled,
            ),
        ]
        .into_iter()
        .chain(
            COLOR_UNIFORM_NAMES
                .iter()
                .zip(self.color.scalars)
                .map(|(name, value)| Uniform::new(*name, value)),
        )
        .chain([Uniform::new(
            "src_to_compositing",
            smithay::backend::renderer::gles::UniformValue::Matrix3x3 {
                matrices: vec![self.color.src_to_compositing],
                transpose: false,
            },
        )])
        .collect()
    }
}

impl Element for ClippedSurfaceElement {
    fn id(&self) -> &Id {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.current_commit(),
        }
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        let _ = scale;
        self.geometry
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.src(),
        }
    }

    fn transform(&self) -> Transform {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.transform(),
        }
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        let damage = match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.damage_since(scale, commit),
        };

        if crate::env_flag!("SHOJI_GAP_DEBUG") {
            match &self.inner {
                ClippedSurfaceInner::Mapped(inner) => {
                    tracing::info!(
                        scale = ?scale,
                        commit = ?commit,
                        geometry = ?self.geometry,
                        inner_geometry = ?inner.geometry(scale),
                        damage = ?damage,
                        "gap debug clipped surface mapped damage"
                    );
                }
            }
        }

        damage
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let ClippedSurfaceInner::Mapped(inner) = &self.inner;
        // The clip's local coordinates only map onto the element's pixels
        // one to one when the quad is the surface's own geometry, untransformed.
        if !self.trust_opaque_regions
            || inner.alpha() < 1.0
            || inner.transform() != Transform::Normal
        {
            return OpaqueRegions::default();
        }
        let Some(inset) = opaque_inset(
            inner.geometry(scale),
            self.geometry,
            self.sample_uv_compensation_enabled > 0.5,
        ) else {
            return OpaqueRegions::default();
        };
        let inner_regions = inner.opaque_regions(scale);
        if inner_regions.is_empty() {
            return OpaqueRegions::default();
        }
        let coverage = clip_coverage_rects(
            self.slot_rect,
            self.mask_rect,
            self.corner_radius,
            self.rect_bounds_enabled > 0.5,
            self.output_scale,
            self.clip_scale,
        );
        inner_regions
            .iter()
            .filter_map(|region| inset_rect(*region, inset))
            .flat_map(|region| {
                coverage
                    .iter()
                    .filter_map(move |covered| region.intersection(*covered))
            })
            .collect()
    }

    fn alpha(&self) -> f32 {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => inner.kind(),
        }
    }
}

impl RenderElement<GlesRenderer> for ClippedSurfaceElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), GlesError> {
        match &self.inner {
            ClippedSurfaceInner::Mapped(inner) => {
                let uniforms = self.uniforms();
                if std::env::var_os("SHOJI_GAP_DEBUG")
                    .is_some_and(|value| value != "0" && !value.is_empty())
                {
                    let view = inner.view();
                    let view_dst_pixels = (
                        view.dst.w.max(0) as f64 * self.output_scale as f64,
                        view.dst.h.max(0) as f64 * self.output_scale as f64,
                    );
                    let src_scale = (
                        dst.size.w as f64 / src.size.w.max(1.0),
                        dst.size.h as f64 / src.size.h.max(1.0),
                    );
                    let dst_vs_view = (
                        dst.size.w as f64 - view_dst_pixels.0,
                        dst.size.h as f64 - view_dst_pixels.1,
                    );
                    tracing::info!(
                        debug_label = self.debug_label(),
                        src = ?src,
                        dst = ?dst,
                        element_geometry = ?self.geometry,
                        inner_geometry = ?inner.geometry(Scale::from((1.0, 1.0))),
                        inner_src = ?inner.src(),
                        inner_view = ?view,
                        inner_transform = ?inner.transform(),
                        inner_alpha = inner.alpha(),
                        inner_kind = ?inner.kind(),
                        src_scale = ?src_scale,
                        view_dst_pixels = ?view_dst_pixels,
                        dst_minus_view_dst = ?dst_vs_view,
                        damage = ?damage,
                        opaque_regions = ?opaque_regions,
                        uniform_count = uniforms.len(),
                        "gap debug clipped surface draw begin"
                    );
                }
                frame.override_default_tex_program(self.program.clone(), uniforms);
                let result = RenderElement::<GlesRenderer>::draw(
                    inner,
                    frame,
                    src,
                    dst,
                    damage,
                    opaque_regions,
                    cache,
                );
                frame.clear_tex_program_override();
                if std::env::var_os("SHOJI_GAP_DEBUG")
                    .is_some_and(|value| value != "0" && !value.is_empty())
                {
                    tracing::info!(
                        debug_label = self.debug_label(),
                        src = ?src,
                        dst = ?dst,
                        result = ?result.as_ref().map(|_| ()),
                        "gap debug clipped surface draw end"
                    );
                }
                result
            }
        }
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

#[cfg(test)]
#[path = "cross_gpu_import_tests.rs"]
mod cross_gpu_import_tests;

#[cfg(test)]
mod tests {
    use super::{clip_coverage_rects, color_uniforms, compute_sample_uv_compensation};
    use cgmath::Vector2;
    use smithay::utils::{Logical, Physical, Point, Rectangle, Scale};

    use crate::backend::visual::{
        PreciseLogicalRect, SnappedLogicalRect, snapped_precise_logical_rect_for_element,
        snapped_precise_logical_rect_in_element_space,
    };

    /// `clipped_surface.frag`'s coverage at the centre of physical pixel
    /// (x, y), in f32 as the GPU computes it.
    fn shader_coverage(
        x: i32,
        y: i32,
        slot: SnappedLogicalRect,
        mask: SnappedLogicalRect,
        radius: [f32; 4],
        rect_bounds: bool,
        output_scale: f32,
        clip_scale: f32,
    ) -> f32 {
        let local = [
            (x as f32 + 0.5) / output_scale,
            (y as f32 + 0.5) / output_scale,
        ];
        if rect_bounds {
            let s = [local[0] - slot.x, local[1] - slot.y];
            if s[0] < 0.0 || s[1] < 0.0 || s[0] > slot.width || s[1] > slot.height {
                return 0.0;
            }
        }
        let c = [local[0] - mask.x, local[1] - mask.y];
        if c[0] < 0.0 || c[1] < 0.0 || c[0] > mask.width || c[1] > mask.height {
            return 0.0;
        }
        let half = [mask.width * 0.5, mask.height * 0.5];
        let p = [c[0] - half[0], c[1] - half[1]];
        let r = if p[0] >= 0.0 {
            if p[1] >= 0.0 { radius[2] } else { radius[1] }
        } else if p[1] >= 0.0 {
            radius[3]
        } else {
            radius[0]
        };
        let q = [p[0].abs() - (half[0] - r), p[1].abs() - (half[1] - r)];
        let outside = (q[0].max(0.0).powi(2) + q[1].max(0.0).powi(2)).sqrt();
        let dist = q[0].max(q[1]).min(0.0) + outside - r;
        let band = 0.5 / clip_scale;
        let t = ((dist + band) / (2.0 * band)).clamp(0.0, 1.0);
        1.0 - t * t * (3.0 - 2.0 * t)
    }

    fn assert_coverage_is_opaque(
        slot: SnappedLogicalRect,
        mask: SnappedLogicalRect,
        radius: [f32; 4],
        rect_bounds: bool,
        scale: f32,
    ) -> usize {
        let rects = clip_coverage_rects(slot, mask, radius, rect_bounds, scale, scale);
        let mut covered = 0;
        for rect in &rects {
            for y in rect.loc.y..rect.loc.y + rect.size.h {
                for x in rect.loc.x..rect.loc.x + rect.size.w {
                    let alpha =
                        shader_coverage(x, y, slot, mask, radius, rect_bounds, scale, scale);
                    assert_eq!(
                        alpha, 1.0,
                        "pixel ({x}, {y}) claimed opaque at coverage {alpha}"
                    );
                    covered += 1;
                }
            }
        }
        covered
    }

    fn logical(x: f32, y: f32, width: f32, height: f32) -> SnappedLogicalRect {
        SnappedLogicalRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn opaque_regions_hold_on_a_quad_rounded_up_at_a_fractional_scale() {
        let rect = |x, y, w, h| Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into());
        let surface = rect(270, 17, 483, 733);
        assert_eq!(super::opaque_inset(surface, surface, false), Some(0));
        assert_eq!(super::opaque_inset(surface, surface, true), Some(2));
        assert_eq!(super::opaque_inset(surface, rect(270, 17, 485, 734), true), Some(2));
        assert_eq!(super::opaque_inset(surface, rect(270, 17, 486, 733), true), None);
        assert_eq!(super::opaque_inset(surface, rect(269, 17, 485, 733), true), None);
    }

    #[test]
    fn coverage_rects_claim_only_fully_covered_pixels() {
        let whole = logical(0.0, 0.0, 400.0, 300.0);
        for scale in [1.0, 1.25, 1.5, 1.6, 2.0] {
            let covered = assert_coverage_is_opaque(whole, whole, [12.0; 4], true, scale);
            let area = (400.0 * scale * 300.0 * scale) as usize;
            assert!(
                covered * 10 > area * 9,
                "scale {scale}: {covered} of {area}"
            );
        }
    }

    #[test]
    fn coverage_rects_follow_per_corner_radii_and_an_inset_mask() {
        let slot = logical(0.0, 0.0, 400.0, 300.0);
        let mask = logical(3.4, 0.0, 390.2, 296.8);
        for scale in [1.0, 1.25, 1.5] {
            assert_coverage_is_opaque(slot, mask, [0.0, 20.0, 6.5, 150.0], true, scale);
            assert_coverage_is_opaque(mask, slot, [8.0, 0.0, 0.0, 8.0], true, scale);
        }
    }

    #[test]
    fn coverage_rects_drop_each_rounded_corner() {
        let whole = logical(0.0, 0.0, 100.0, 100.0);
        let rects = clip_coverage_rects(whole, whole, [10.0, 0.0, 10.0, 0.0], true, 1.0, 1.0);
        let claims = |x: i32, y: i32| rects.iter().any(|rect| rect.contains((x, y)));
        assert!(!claims(2, 2));
        assert!(!claims(97, 97));
        assert!(claims(97, 2));
        assert!(claims(2, 97));
        assert!(claims(50, 50));
    }

    /// Draws an opaque white surface through the real shader over a red
    /// target, with the claimed rects passed as the frame's opaque regions
    /// (drawn unblended, as the damage tracker does), and reads every claimed
    /// pixel back: one the shader covers partly would come back short of
    /// opaque white.
    #[test]
    #[ignore = "needs a render node; draws offscreen only"]
    fn coverage_rects_are_opaque_white_on_the_gpu() {
        use smithay::backend::{
            allocator::{Fourcc, gbm::GbmDevice},
            drm::DrmDeviceFd,
            egl::{EGLContext, EGLDisplay},
            renderer::{
                Bind, ExportMem, Frame, ImportMem, Offscreen, Renderer,
                gles::{GlesRenderer, GlesTexture, Uniform, UniformValue},
            },
        };
        use smithay::utils::{DeviceFd, Size, Transform};
        use std::os::fd::OwnedFd;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/dri/renderD128")
            .expect("a render node");
        let gbm = GbmDevice::new(DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)))).unwrap();
        let display = unsafe { EGLDisplay::new(gbm) }.unwrap();
        let mut renderer =
            unsafe { GlesRenderer::new(EGLContext::new(&display).unwrap()) }.unwrap();
        let program = super::ClippedSurfaceElement::program(&mut renderer).unwrap();

        let (width, height) = (151, 97);
        let size: Size<i32, Physical> = Size::from((width, height));
        let white = vec![255u8; (width * height * 4) as usize];
        let texture = renderer
            .import_memory(&white, Fourcc::Abgr8888, Size::from((width, height)), false)
            .unwrap();
        let identity = [1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        for scale in [1.0f32, 1.25, 1.5] {
            let element = [width as f32 / scale, height as f32 / scale];
            let slot = logical(0.0, 0.0, element[0], element[1]);
            let mask = logical(1.3, 0.0, element[0] - 2.1, element[1] - 0.7);
            let radius = [12.0f32, 0.0, 6.5, 30.0];
            let claimed = clip_coverage_rects(slot, mask, radius, true, scale, scale);
            let uniforms = vec![
                Uniform::new("clip_scale", scale),
                Uniform::new("slot_origin", [slot.x, slot.y]),
                Uniform::new("slot_size", [slot.width, slot.height]),
                Uniform::new("mask_origin", [mask.x, mask.y]),
                Uniform::new("mask_size", [mask.width, mask.height]),
                Uniform::new("corner_radius", radius),
                Uniform::new("rect_bounds_enabled", 1.0f32),
                Uniform::new(
                    "input_to_local",
                    UniformValue::Matrix3x3 {
                        matrices: vec![[element[0], 0.0, 0.0, 0.0, element[1], 0.0, 0.0, 0.0, 1.0]],
                        transpose: false,
                    },
                ),
                Uniform::new("sample_uv_tl", [0.0f32, 0.0]),
                Uniform::new("sample_uv_br", [1.0f32, 1.0]),
                Uniform::new("adjusted_sample_uv_br", [1.0f32, 1.0]),
                Uniform::new("sample_buffer_size", [width as f32, height as f32]),
                Uniform::new("sample_uv_snap_axes", [0.0f32, 0.0]),
                Uniform::new("sample_uv_compensation_enabled", 0.0f32),
                Uniform::new("src_transfer", 0.0f32),
                Uniform::new(
                    "src_to_compositing",
                    UniformValue::Matrix3x3 {
                        matrices: vec![identity],
                        transpose: false,
                    },
                ),
                Uniform::new("src_ref_nits", 203.0f32),
                Uniform::new("src_pq_lo", 0.0f32),
                Uniform::new("src_pq_hi", 1.0f32),
                Uniform::new("dst_pq_hi", 1.0f32),
                Uniform::new("dst_headroom", 1.0f32),
                Uniform::new("encode_gamma", 0.0f32),
            ];
            let mut target: GlesTexture = Offscreen::create_buffer(
                &mut renderer,
                Fourcc::Abgr8888,
                Size::from((width, height)),
            )
            .unwrap();
            let mut framebuffer = renderer.bind(&mut target).unwrap();
            let full = Rectangle::from_size(size);
            {
                let mut frame = renderer
                    .render(&mut framebuffer, size, Transform::Normal)
                    .unwrap();
                frame.clear([1.0, 0.0, 0.0, 1.0].into(), &[full]).unwrap();
                frame
                    .render_texture_from_to(
                        &texture,
                        Rectangle::from_size(Size::from((width as f64, height as f64))),
                        full,
                        &[full],
                        &claimed,
                        Transform::Normal,
                        1.0,
                        Some(&program),
                        &uniforms,
                    )
                    .unwrap();
                frame.finish().unwrap().wait().unwrap();
            }
            let mapping = renderer
                .copy_framebuffer(
                    &framebuffer,
                    Rectangle::from_size((width, height).into()),
                    Fourcc::Abgr8888,
                )
                .unwrap();
            let pixels = renderer.map_texture(&mapping).unwrap().to_vec();
            let pixel = |x: i32, y: i32| {
                let at = ((y * width + x) * 4) as usize;
                [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
            };
            let mut checked = 0;
            for rect in &claimed {
                for y in rect.loc.y..rect.loc.y + rect.size.h {
                    for x in rect.loc.x..rect.loc.x + rect.size.w {
                        assert_eq!(pixel(x, y), [255; 4], "scale {scale}: claimed ({x}, {y})");
                        checked += 1;
                    }
                }
            }
            // The rounded corners and the trimmed left edge still show the
            // red under them, so the clip really cut there.
            assert_eq!(pixel(0, 0), [255, 0, 0, 255], "scale {scale}");
            assert_eq!(pixel(0, height - 1), [255, 0, 0, 255], "scale {scale}");
            assert!(
                checked * 10 > (width * height * 7) as usize,
                "scale {scale}: {checked}"
            );
            eprintln!(
                "scale {scale}: {checked} claimed pixels of {} read back opaque white",
                width * height
            );
        }
    }

    #[test]
    fn coverage_rects_are_empty_for_a_mask_thinner_than_its_edge() {
        let thin = logical(0.0, 0.0, 0.8, 100.0);
        assert!(clip_coverage_rects(thin, thin, [0.0; 4], true, 1.0, 1.0).is_empty());
    }

    #[test]
    fn leaves_matching_projection_unchanged() {
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
        );

        assert!(!compensation.enabled);
        assert_eq!(compensation.adjusted_uv_br, compensation.uv_br);
    }

    #[test]
    fn expands_sampling_when_projection_is_one_pixel_wider() {
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2646.0, 1586.0),
            Vector2::new(2647.0, 1586.0),
        );

        assert!(compensation.enabled);
        assert!(compensation.adjusted_uv_br[0] > compensation.uv_br[0]);
        assert_eq!(compensation.adjusted_uv_br[1], compensation.uv_br[1]);
    }

    #[test]
    fn shrinks_sampling_when_projection_is_one_pixel_shorter() {
        // projected_y < sampled_y by 1 px. Snap should activate and
        // adjusted_uv_br[1] should be BELOW uv_br[1] so that each output row
        // N lands cleanly on texel N (and the extra source texel falls off
        // the right edge). Expanding instead would make nearest-neighbor drop
        // a row in the middle — the kitty resize artifact.
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(1230.0, 796.0),
            Vector2::new(1230.0, 796.0),
            Vector2::new(1230.0, 796.0),
            Vector2::new(1230.0, 795.0),
        );

        assert!(compensation.enabled);
        assert_eq!(compensation.snap_axes, [0.0, 1.0]);
        assert_eq!(compensation.adjusted_uv_br[0], compensation.uv_br[0]);
        assert!(compensation.adjusted_uv_br[1] < compensation.uv_br[1]);
    }

    #[test]
    fn shrinks_sampling_for_fractional_projection_undershoot() {
        // projected_x slightly > sampled_x (0.2539, below min 0.5): no snap.
        // projected_y < sampled_y by 0.7441: snap activates, adjusted_uv_br[1]
        // shrinks so nearest-neighbor maps 1:1 instead of dropping a row.
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(1890.0, 1063.0),
            Vector2::new(1890.0, 1063.0),
            Vector2::new(1890.0, 1063.0),
            Vector2::new(1890.2539, 1062.2559),
        );

        assert!(compensation.enabled);
        assert_eq!(compensation.snap_axes, [0.0, 1.0]);
        assert_eq!(compensation.adjusted_uv_br[0], compensation.uv_br[0]);
        assert!(compensation.adjusted_uv_br[1] < compensation.uv_br[1]);
    }

    #[test]
    fn compensates_when_source_texels_are_one_pixel_shorter_on_both_axes() {
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(1919.0, 1199.0),
            Vector2::new(1919.0, 1199.0),
            Vector2::new(1919.0, 1199.0),
            Vector2::new(1920.0, 1200.0),
        );

        assert!(compensation.enabled);
        assert_eq!(compensation.snap_axes, [1.0, 1.0]);
        assert!(compensation.adjusted_uv_br[0] > compensation.uv_br[0]);
        assert!(compensation.adjusted_uv_br[1] > compensation.uv_br[1]);
    }

    #[test]
    fn leaves_intentional_large_scaling_mismatch_unchanged() {
        let compensation = compute_sample_uv_compensation(
            Vector2::new(0.0, 0.0),
            Vector2::new(640.0, 480.0),
            Vector2::new(640.0, 480.0),
            Vector2::new(640.0, 480.0),
            Vector2::new(800.0, 600.0),
        );

        assert!(!compensation.enabled);
        assert_eq!(compensation.snap_axes, [0.0, 0.0]);
        assert_eq!(compensation.adjusted_uv_br, compensation.uv_br);
    }

    #[test]
    fn output_origin_aware_snap_rect_avoids_false_client_gap() {
        let output_scale = Scale::from((1.25, 1.25));
        let output_origin = Point::<i32, Logical>::from((1537, 0));
        let element_geometry =
            Rectangle::<i32, Physical>::new(Point::from((0, 0)), (1000, 750).into());
        let element_rect = PreciseLogicalRect {
            x: element_geometry.loc.x as f32 / output_scale.x as f32 + output_origin.x as f32,
            y: element_geometry.loc.y as f32 / output_scale.y as f32 + output_origin.y as f32,
            width: element_geometry.size.w as f32 / output_scale.x as f32,
            height: element_geometry.size.h as f32 / output_scale.y as f32,
        };
        let clip_rect = PreciseLogicalRect {
            x: 1537.32,
            y: 0.0,
            width: 799.36,
            height: 600.0,
        };

        let snapped_with_output_origin = snapped_precise_logical_rect_for_element(
            clip_rect,
            element_rect,
            output_origin,
            output_scale,
        );
        let snapped_with_absolute_global =
            snapped_precise_logical_rect_in_element_space(clip_rect, element_rect, output_scale);

        assert_eq!(snapped_with_output_origin.x, 0.0);
        assert_eq!(snapped_with_output_origin.y, 0.0);
        assert_eq!(snapped_with_output_origin.width, 800.0);
        assert_eq!(snapped_with_output_origin.height, 600.0);
        assert_eq!(snapped_with_absolute_global.x, 0.8);
        assert_eq!(snapped_with_absolute_global.y, 0.0);
        assert_eq!(snapped_with_absolute_global.width, 799.2);
        assert_eq!(snapped_with_absolute_global.height, 600.0);
    }

    /// Tagged SDR becomes sRGB-relative values on every target, so the
    /// native-gamut stretch reaches it as it reaches untagged windows; HDR
    /// content goes into the target's own primaries and keeps its colours.
    #[test]
    fn tagged_sdr_is_stretched_with_untagged_windows_and_hdr_content_is_not() {
        use crate::color::colorimetry::{chromaticity_conversion_matrix, to_gl_mat3};
        use crate::color::primaries::{BT2020, Chromaticity, PrimariesChromaticities, SRGB};

        let pq_bt2020 = crate::color::ImageDescription {
            primaries: crate::color::ColorPrimaries::Bt2020,
            tf: crate::color::TransferCharacteristics::St2084Pq,
            luminances: None,
            max_cll: None,
            max_fall: None,
            mastering_max: None,
            target_luminance: None,
        };
        let expected = to_gl_mat3(&chromaticity_conversion_matrix(BT2020, SRGB));
        let native = PrimariesChromaticities {
            red: Chromaticity {
                x: 0.6826,
                y: 0.3164,
            },
            green: Chromaticity {
                x: 0.2451,
                y: 0.7139,
            },
            blue: Chromaticity {
                x: 0.1396,
                y: 0.0439,
            },
            white: Chromaticity {
                x: 0.3125,
                y: 0.3291,
            },
        };
        for primaries in [SRGB, native] {
            let _target =
                crate::color::RenderColorTargetGuard::new(crate::color::RenderColorTarget {
                    headroom: 3.0,
                    encode_gamma: 2.2,
                    primaries,
                });
            assert_eq!(color_uniforms(Some(pq_bt2020)).src_to_compositing, expected);
            let graded = crate::color::ImageDescription {
                max_cll: Some(1000),
                ..pq_bt2020
            };
            assert_eq!(
                color_uniforms(Some(graded)).src_to_compositing,
                to_gl_mat3(&chromaticity_conversion_matrix(BT2020, primaries))
            );
        }
    }
}
