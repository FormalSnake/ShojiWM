//! A buffer one GPU rendered, sampled by another GPU's renderer through the shader client
//! surfaces are drawn with, on the render nodes of a hybrid laptop with an Intel and an
//! NVIDIA GPU. Opens render nodes only, never a card node, and draws offscreen.
//!
//! ```sh
//! cargo test -p shojiwm_lib cross_gpu_import -- --ignored --nocapture
//! ```

use std::{fs, os::fd::OwnedFd, path::Path};

use smithay::{
    backend::{
        allocator::{
            Buffer as _, Fourcc, Modifier,
            dmabuf::{AsDmabuf, Dmabuf},
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::DrmDeviceFd,
        egl::{EGLContext, EGLDisplay},
        renderer::{
            Bind, ExportMem, Frame, ImportDma, Offscreen, Renderer,
            gles::{GlesRenderer, GlesTexture, Uniform},
        },
    },
    utils::{DeviceFd, Rectangle, Size, Transform},
};

use super::ClippedSurfaceElement;

const SIZE: i32 = 16;
const COLOR: [f32; 4] = [0.2, 0.6, 0.8, 1.0];

struct Gpu {
    node: String,
    gbm: GbmDevice<DrmDeviceFd>,
    renderer: GlesRenderer,
}

fn render_node(driver: &[&str]) -> Option<String> {
    (128..136).map(|minor| format!("renderD{minor}")).find(|node| {
        fs::read_link(Path::new("/sys/class/drm").join(node).join("device/driver"))
            .ok()
            .and_then(|link| link.file_name()?.to_str().map(str::to_owned))
            .is_some_and(|name| driver.contains(&name.as_str()))
    })
}

fn open(driver: &[&str]) -> Option<Gpu> {
    let node = render_node(driver)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/dev/dri/{node}"))
        .ok()?;
    let fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
    let gbm = GbmDevice::new(fd).ok()?;
    let display = unsafe { EGLDisplay::new(gbm.clone()) }.ok()?;
    let context = EGLContext::new(&display).ok()?;
    let renderer = unsafe { GlesRenderer::new(context) }.ok()?;
    Some(Gpu {
        node,
        gbm,
        renderer,
    })
}

fn gpus() -> Option<(Gpu, Gpu)> {
    let intel = open(&["i915", "xe"]);
    let nvidia = open(&["nvidia"]);
    match (intel, nvidia) {
        (Some(intel), Some(nvidia)) => Some((intel, nvidia)),
        _ => {
            eprintln!("skipped: needs an Intel and an NVIDIA render node");
            None
        }
    }
}

/// A buffer `gpu` allocates with one of `modifiers` and fills with `COLOR`.
fn rendered_buffer(gpu: &mut Gpu, modifiers: &[Modifier], flags: GbmBufferFlags) -> Dmabuf {
    let mut allocator = GbmAllocator::new(gpu.gbm.clone(), flags);
    let buffer = allocator
        .create_buffer_with_flags(SIZE as u32, SIZE as u32, Fourcc::Argb8888, modifiers, flags)
        .unwrap_or_else(|error| panic!("{} allocates {modifiers:?}: {error}", gpu.node));
    let mut dmabuf = buffer.export().unwrap();
    {
        let mut framebuffer = gpu.renderer.bind(&mut dmabuf).unwrap();
        let mut frame = gpu
            .renderer
            .render(&mut framebuffer, Size::from((SIZE, SIZE)), Transform::Normal)
            .unwrap();
        frame
            .clear(COLOR.into(), &[Rectangle::from_size(Size::from((SIZE, SIZE)))])
            .unwrap();
        frame.finish().unwrap().wait().unwrap();
    }
    dmabuf
}

/// The tiled modifiers `gpu` renders to, its vendor's.
fn own_modifiers(gpu: &Gpu) -> Vec<Modifier> {
    gpu.renderer
        .egl_context()
        .dmabuf_render_formats()
        .iter()
        .filter(|format| format.code == Fourcc::Argb8888)
        .map(|format| format.modifier)
        .filter(|modifier| matches!(u64::from(*modifier) >> 56, 0x01..=0x03))
        .collect()
}

/// `texture` drawn by `gpu` through the client surface shader into an offscreen target, and
/// the centre pixel read back as RGBA.
fn draw_through_surface_shader(gpu: &mut Gpu, texture: &GlesTexture) -> [u8; 4] {
    let program = ClippedSurfaceElement::program(&mut gpu.renderer).unwrap();
    let identity = [1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    let uniforms = [
        Uniform::new("clip_scale", 1.0f32),
        Uniform::new("slot_origin", [0.0f32, 0.0]),
        Uniform::new("slot_size", [1.0f32, 1.0]),
        Uniform::new("mask_origin", [-1.0f32, -1.0]),
        Uniform::new("mask_size", [3.0f32, 3.0]),
        Uniform::new("corner_radius", [0.0f32; 4]),
        Uniform::new("rect_bounds_enabled", 0.0f32),
        Uniform::new(
            "input_to_local",
            smithay::backend::renderer::gles::UniformValue::Matrix3x3 {
                matrices: vec![identity],
                transpose: false,
            },
        ),
        Uniform::new("sample_uv_tl", [0.0f32, 0.0]),
        Uniform::new("sample_uv_br", [1.0f32, 1.0]),
        Uniform::new("adjusted_sample_uv_br", [1.0f32, 1.0]),
        Uniform::new("sample_buffer_size", [SIZE as f32, SIZE as f32]),
        Uniform::new("sample_uv_snap_axes", [0.0f32, 0.0]),
        Uniform::new("sample_uv_compensation_enabled", 0.0f32),
        Uniform::new("src_transfer", 0.0f32),
        Uniform::new(
            "src_to_compositing",
            smithay::backend::renderer::gles::UniformValue::Matrix3x3 {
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
    let mut target: GlesTexture =
        Offscreen::create_buffer(&mut gpu.renderer, Fourcc::Abgr8888, Size::from((SIZE, SIZE)))
            .unwrap();
    let mut framebuffer = gpu.renderer.bind(&mut target).unwrap();
    let full = Rectangle::from_size(Size::from((SIZE, SIZE)));
    {
        let mut frame = gpu
            .renderer
            .render(&mut framebuffer, Size::from((SIZE, SIZE)), Transform::Normal)
            .unwrap();
        frame.clear([0.0, 0.0, 0.0, 0.0].into(), &[full]).unwrap();
        frame
            .render_texture_from_to(
                texture,
                Rectangle::from_size(Size::from((SIZE as f64, SIZE as f64))),
                full,
                &[full],
                &[],
                Transform::Normal,
                1.0,
                Some(&program),
                &uniforms,
            )
            .unwrap();
        frame.finish().unwrap().wait().unwrap();
    }
    let mapping = gpu
        .renderer
        .copy_framebuffer(&framebuffer, Rectangle::from_size(Size::from((SIZE, SIZE))), Fourcc::Abgr8888)
        .unwrap();
    let pixels = gpu.renderer.map_texture(&mapping).unwrap();
    let centre = ((SIZE / 2 * SIZE + SIZE / 2) * 4) as usize;
    pixels[centre..centre + 4].try_into().unwrap()
}

fn assert_color(pixel: [u8; 4], what: &str) {
    let expected = COLOR.map(|channel| (channel * 255.0).round() as i32);
    let close = pixel
        .iter()
        .zip(expected)
        .all(|(got, want)| (*got as i32 - want).abs() <= 2);
    assert!(close, "{what}: read {pixel:?}, expected about {expected:?}");
}

#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_import_intel_linear_is_drawn_by_nvidia_through_the_surface_shader() {
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    let dmabuf = rendered_buffer(&mut intel, &[Modifier::Linear], GbmBufferFlags::RENDERING);
    assert_eq!(dmabuf.format().modifier, Modifier::Linear);
    let texture = nvidia
        .renderer
        .import_dmabuf(&dmabuf, None)
        .expect("NVIDIA imports Intel's LINEAR buffer");
    assert!(
        !nvidia
            .renderer
            .egl_context()
            .dmabuf_render_formats()
            .contains(&dmabuf.format()),
        "LINEAR is external-only on NVIDIA, so it goes through the EXTERNAL variant"
    );
    let pixel = draw_through_surface_shader(&mut nvidia, &texture);
    assert_color(pixel, "Intel LINEAR drawn on NVIDIA");
    eprintln!("{} -> {}: {pixel:?}", intel.node, nvidia.node);
}

#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_import_each_gpu_draws_its_own_buffers_through_the_surface_shader() {
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    for gpu in [&mut intel, &mut nvidia] {
        let own = own_modifiers(gpu);
        let dmabuf = rendered_buffer(gpu, &own, GbmBufferFlags::RENDERING);
        let texture = gpu.renderer.import_dmabuf(&dmabuf, None).unwrap();
        let pixel = draw_through_surface_shader(gpu, &texture);
        assert_color(pixel, &format!("{} drawing its own buffer", gpu.node));
        eprintln!(
            "{}: modifier {:#x}, {pixel:?}",
            gpu.node,
            u64::from(dmabuf.format().modifier)
        );
    }
}

/// The imports the feedback steers clients away from fail on the other GPU, so
/// `dmabuf_imported` has to accept a buffer any GPU imports.
#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_import_tiled_buffers_stay_on_their_gpu() {
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    let tiled = own_modifiers(&intel);
    let intel_tiled = rendered_buffer(&mut intel, &tiled, GbmBufferFlags::RENDERING);
    assert_eq!(u64::from(intel_tiled.format().modifier) >> 56, 0x01);
    assert!(
        nvidia.renderer.import_dmabuf(&intel_tiled, None).is_err(),
        "NVIDIA imported Intel's tiled {:#x}",
        u64::from(intel_tiled.format().modifier)
    );

    let nvidia_own = own_modifiers(&nvidia);
    let nvidia_tiled = rendered_buffer(&mut nvidia, &nvidia_own, GbmBufferFlags::RENDERING);
    assert_eq!(u64::from(nvidia_tiled.format().modifier) >> 56, 0x03);
    assert!(
        intel.renderer.import_dmabuf(&nvidia_tiled, None).is_err(),
        "Intel imported NVIDIA's {:#x}",
        u64::from(nvidia_tiled.format().modifier)
    );
}
