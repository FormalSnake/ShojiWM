//! A buffer one GPU rendered, sampled by another GPU's renderer through the shader client
//! surfaces are drawn with, on the render nodes of a hybrid laptop with an Intel and an
//! NVIDIA GPU. Opens render nodes only, never a card node, and draws offscreen. The pattern
//! probes fill each buffer with pixels naming their own place, so a wrong pitch, offset or
//! axis shows as wrong pixels where one flat colour would not.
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
            Bind, ExportMem, Frame, ImportDma, Offscreen, Renderer, Texture,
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
    (128..136)
        .map(|minor| format!("renderD{minor}"))
        .find(|node| {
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
            .render(
                &mut framebuffer,
                Size::from((SIZE, SIZE)),
                Transform::Normal,
            )
            .unwrap();
        frame
            .clear(
                COLOR.into(),
                &[Rectangle::from_size(Size::from((SIZE, SIZE)))],
            )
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
    let mut target: GlesTexture = Offscreen::create_buffer(
        &mut gpu.renderer,
        Fourcc::Abgr8888,
        Size::from((SIZE, SIZE)),
    )
    .unwrap();
    let mut framebuffer = gpu.renderer.bind(&mut target).unwrap();
    let full = Rectangle::from_size(Size::from((SIZE, SIZE)));
    {
        let mut frame = gpu
            .renderer
            .render(
                &mut framebuffer,
                Size::from((SIZE, SIZE)),
                Transform::Normal,
            )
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
        .copy_framebuffer(
            &framebuffer,
            Rectangle::from_size(Size::from((SIZE, SIZE))),
            Fourcc::Abgr8888,
        )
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

/// The ARGB8888 word for pixel (x, y): blue is x's low byte, green y's, red the two high
/// nibbles, so a shear, a shifted row or a mirrored axis lands on a pixel naming the wrong place.
fn pattern_word(x: i32, y: i32) -> u32 {
    let red = ((x >> 8) & 0xf) | (((y >> 8) & 0xf) << 4);
    0xff00_0000 | ((red as u32) << 16) | (((y & 0xff) as u32) << 8) | (x & 0xff) as u32
}

/// The pattern as tightly packed ARGB8888 bytes.
fn pattern_bytes(width: i32, height: i32) -> Vec<u8> {
    (0..height)
        .flat_map(|y| (0..width).flat_map(move |x| pattern_word(x, y).to_le_bytes()))
        .collect()
}

const AWKWARD_SIZES: [(i32, i32); 4] = [(193, 263), (540, 210), (675, 263), (1920, 1080)];

/// A LINEAR buffer `gpu` allocates, the pattern written through a CPU mapping at the
/// buffer's own stride and offset.
fn cpu_pattern_buffer(gpu: &mut Gpu, width: i32, height: i32) -> Dmabuf {
    use smithay::backend::allocator::dmabuf::{DmabufMappingMode, DmabufSyncFlags};
    let flags = GbmBufferFlags::RENDERING | GbmBufferFlags::LINEAR;
    let mut allocator = GbmAllocator::new(gpu.gbm.clone(), flags);
    let buffer = allocator
        .create_buffer_with_flags(
            width as u32,
            height as u32,
            Fourcc::Argb8888,
            &[Modifier::Linear],
            flags,
        )
        .or_else(|_| {
            allocator.create_buffer_with_flags(
                width as u32,
                height as u32,
                Fourcc::Argb8888,
                &[Modifier::Linear],
                GbmBufferFlags::LINEAR,
            )
        })
        .unwrap();
    let exported = buffer.export().unwrap();
    // A buffer made without modifiers exports as INVALID, which an importer reads as its own
    // implicit layout (NVIDIA's is block linear), so the plane is named LINEAR explicitly.
    let mut builder = Dmabuf::builder(
        (width, height),
        Fourcc::Argb8888,
        Modifier::Linear,
        smithay::backend::allocator::dmabuf::DmabufFlags::empty(),
    );
    builder.add_plane(
        exported
            .handles()
            .next()
            .unwrap()
            .try_clone_to_owned()
            .unwrap(),
        exported.offsets().next().unwrap(),
        exported.strides().next().unwrap(),
    );
    let dmabuf = builder.build().unwrap();
    let stride = dmabuf.strides().next().unwrap() as usize;
    let offset = dmabuf.offsets().next().unwrap() as usize;
    assert_eq!(
        offset, 0,
        "mapping a plane at a non-zero offset is not probed"
    );
    let mapping = dmabuf
        .map_plane(0, DmabufMappingMode::READ | DmabufMappingMode::WRITE)
        .unwrap();
    dmabuf
        .sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::WRITE)
        .unwrap();
    let packed = pattern_bytes(width, height);
    let row = width as usize * 4;
    for y in 0..height as usize {
        let destination = unsafe {
            std::slice::from_raw_parts_mut((mapping.ptr() as *mut u8).add(y * stride), row)
        };
        destination.copy_from_slice(&packed[y * row..(y + 1) * row]);
    }
    dmabuf
        .sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::WRITE)
        .unwrap();
    dmabuf
}

/// A buffer `gpu` allocates with one of `modifiers`, the pattern drawn into it by `gpu`'s own
/// renderer from a memory texture, the way a GL client fills its buffer.
fn gpu_pattern_buffer(
    gpu: &mut Gpu,
    modifiers: &[Modifier],
    width: i32,
    height: i32,
) -> Option<Dmabuf> {
    use smithay::backend::renderer::ImportMem;
    let flags = GbmBufferFlags::RENDERING;
    let mut allocator = GbmAllocator::new(gpu.gbm.clone(), flags);
    let buffer = allocator
        .create_buffer_with_flags(
            width as u32,
            height as u32,
            Fourcc::Argb8888,
            modifiers,
            flags,
        )
        .unwrap_or_else(|error| panic!("{} allocates {modifiers:?}: {error}", gpu.node));
    let mut dmabuf = buffer.export().unwrap();
    let source = gpu
        .renderer
        .import_memory(
            &pattern_bytes(width, height),
            Fourcc::Argb8888,
            Size::from((width, height)),
            false,
        )
        .unwrap();
    let size = Size::from((width, height));
    let full = Rectangle::from_size(size);
    {
        let Ok(mut framebuffer) = gpu.renderer.bind(&mut dmabuf) else {
            eprintln!("{} cannot render into {modifiers:?}", gpu.node);
            return None;
        };
        let mut frame = gpu
            .renderer
            .render(&mut framebuffer, size, Transform::Normal)
            .unwrap();
        frame
            .render_texture_from_to(
                &source,
                Rectangle::from_size(Size::from((width as f64, height as f64))),
                full,
                &[full],
                &[],
                Transform::Normal,
                1.0,
                None,
                &[],
            )
            .unwrap();
        frame.finish().unwrap().wait().unwrap();
    }
    Some(dmabuf)
}

fn surface_uniforms(width: i32, height: i32) -> Vec<Uniform<'static>> {
    let identity = [1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    vec![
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
        Uniform::new("sample_buffer_size", [width as f32, height as f32]),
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
    ]
}

/// `texture` drawn 1:1 by `gpu` through the client surface shader, read back as ARGB8888
/// rows, top row first.
fn draw_pattern_through_surface_shader(gpu: &mut Gpu, texture: &GlesTexture) -> Vec<u8> {
    let (width, height) = (texture.size().w, texture.size().h);
    let size: Size<i32, smithay::utils::Physical> = Size::from((width, height));
    let program = ClippedSurfaceElement::program(&mut gpu.renderer).unwrap();
    let uniforms = surface_uniforms(width, height);
    let mut target: GlesTexture = Offscreen::create_buffer(
        &mut gpu.renderer,
        Fourcc::Abgr8888,
        Size::from((width, height)),
    )
    .unwrap();
    let mut framebuffer = gpu.renderer.bind(&mut target).unwrap();
    let full = Rectangle::from_size(size);
    {
        let mut frame = gpu
            .renderer
            .render(&mut framebuffer, size, Transform::Normal)
            .unwrap();
        frame.clear([0.0, 0.0, 0.0, 0.0].into(), &[full]).unwrap();
        frame
            .render_texture_from_to(
                texture,
                Rectangle::from_size(Size::from((width as f64, height as f64))),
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
        .copy_framebuffer(
            &framebuffer,
            Rectangle::from_size(Size::from((width, height))),
            Fourcc::Argb8888,
        )
        .unwrap();
    gpu.renderer.map_texture(&mapping).unwrap().to_vec()
}

/// How many pixels of `read` differ from the pattern, with the first few named.
fn pattern_mismatches(read: &[u8], width: i32, height: i32) -> (usize, Vec<String>) {
    let mut count = 0;
    let mut first = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let at = ((y * width + x) * 4) as usize;
            let got = u32::from_le_bytes(read[at..at + 4].try_into().unwrap());
            let want = pattern_word(x, y);
            if got != want {
                count += 1;
                if first.len() < 4 && y > 0 {
                    let decoded = (
                        (got & 0xff) as i32 | ((((got >> 16) & 0xf) as i32) << 8),
                        ((got >> 8) & 0xff) as i32 | ((((got >> 20) & 0xf) as i32) << 8),
                    );
                    first.push(format!(
                        "({x},{y}) read {got:#010x} which names {decoded:?}"
                    ));
                }
            }
        }
    }
    (count, first)
}

fn exporter(dmabuf: &Dmabuf) -> String {
    use std::os::fd::AsRawFd;
    let fd = dmabuf.handles().next().unwrap().as_raw_fd();
    fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))
        .ok()
        .and_then(|info| {
            info.lines().find_map(|line| {
                line.strip_prefix("exp_name:")
                    .map(|name| name.trim().to_owned())
            })
        })
        .unwrap_or_default()
}

/// Imports `dmabuf` on `to`, draws it 1:1 through the surface shader and counts the pixels
/// that differ from the pattern.
fn probe_direct(to: &mut Gpu, dmabuf: &Dmabuf, what: &str) -> usize {
    let (width, height) = (dmabuf.width() as i32, dmabuf.height() as i32);
    let texture = match to.renderer.import_dmabuf(dmabuf, None) {
        Ok(texture) => texture,
        Err(error) => {
            eprintln!(
                "{what} {width}x{height}: {} refuses the import: {error}",
                to.node
            );
            return usize::MAX;
        }
    };
    let read = draw_pattern_through_surface_shader(to, &texture);
    let (count, first) = pattern_mismatches(&read, width, height);
    eprintln!(
        "{what} {width}x{height} exporter {} modifier {:#x} stride {} offset {} -> {}: {count} of {} pixels wrong {first:?}",
        exporter(dmabuf),
        u64::from(dmabuf.format().modifier),
        dmabuf.strides().next().unwrap(),
        dmabuf.offsets().next().unwrap(),
        to.node,
        width * height,
    );
    count
}

#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_pattern_direct_import_census() {
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    for (width, height) in AWKWARD_SIZES {
        let cpu = cpu_pattern_buffer(&mut intel, width, height);
        probe_direct(&mut intel, &cpu, "intel cpu-written LINEAR on intel");
        probe_direct(&mut nvidia, &cpu, "intel cpu-written LINEAR on nvidia");
        if let Some(drawn) = gpu_pattern_buffer(&mut intel, &[Modifier::Linear], width, height) {
            probe_direct(&mut intel, &drawn, "intel gpu-drawn LINEAR on intel");
            probe_direct(&mut nvidia, &drawn, "intel gpu-drawn LINEAR on nvidia");
        }
        let cpu = cpu_pattern_buffer(&mut nvidia, width, height);
        probe_direct(&mut nvidia, &cpu, "nvidia cpu-written LINEAR on nvidia");
        if std::env::var_os("SHOJI_PROBE_INTEL_SAMPLES_NVIDIA").is_some() {
            probe_direct(&mut intel, &cpu, "nvidia cpu-written LINEAR on intel");
        }
        if let Some(drawn) = gpu_pattern_buffer(&mut nvidia, &[Modifier::Linear], width, height) {
            probe_direct(&mut nvidia, &drawn, "nvidia gpu-drawn LINEAR on nvidia");
            if std::env::var_os("SHOJI_PROBE_INTEL_SAMPLES_NVIDIA").is_some() {
                probe_direct(&mut intel, &drawn, "nvidia gpu-drawn LINEAR on intel");
            }
        }
    }
}

/// `dmabuf`'s first plane named again at `width` x `height`, keeping its stride and offset.
fn narrowed(dmabuf: &Dmabuf, width: i32, height: i32) -> Dmabuf {
    let mut builder = Dmabuf::builder(
        (width, height),
        dmabuf.format().code,
        dmabuf.format().modifier,
        smithay::backend::allocator::dmabuf::DmabufFlags::empty(),
    );
    builder.add_plane(
        dmabuf
            .handles()
            .next()
            .unwrap()
            .try_clone_to_owned()
            .unwrap(),
        dmabuf.offsets().next().unwrap(),
        dmabuf.strides().next().unwrap(),
    );
    builder.build().unwrap()
}

#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_pattern_pitch_alignment_census() {
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    for (width, height) in AWKWARD_SIZES {
        for align_px in [8, 16, 32, 64] {
            let padded = (width + align_px - 1) / align_px * align_px;
            let Some(drawn) = gpu_pattern_buffer(&mut intel, &[Modifier::Linear], padded, height)
            else {
                continue;
            };
            let wrong = probe_direct(
                &mut nvidia,
                &narrowed(&drawn, width, height),
                &format!("intel LINEAR pitch {} bytes on nvidia", padded * 4),
            );
            if padded * 4 % 32 == 0 {
                assert_eq!(
                    wrong,
                    0,
                    "a pitch of {} bytes is one NVIDIA reads",
                    padded * 4
                );
            }
        }
    }
}

use crate::backend::tty::foreign_buffer::{self, Path as CopyPath};

/// `client` copied for `to` along `path` by its owner `from` (None: through a CPU mapping),
/// drawn 1:1 through the surface shader and compared with the pattern. Returns the wrong
/// pixel count and the time the copy took.
fn probe_copy(
    from: Option<&mut Gpu>,
    to: &mut Gpu,
    path: CopyPath,
    client: &Dmabuf,
    what: &str,
) -> (usize, std::time::Duration) {
    let (width, height) = (client.width() as i32, client.height() as i32);
    let started = std::time::Instant::now();
    let owner = from.map(|gpu| &mut gpu.renderer);
    let copy = foreign_buffer::copy_for_probe(owner, &mut to.renderer, path, client, None, None)
        .unwrap_or_else(|error| panic!("{what}: the copy failed: {error}"));
    let spent = started.elapsed();
    let read = draw_pattern_through_surface_shader(to, copy.texture());
    let (count, first) = pattern_mismatches(&read, width, height);
    eprintln!(
        "{what} {width}x{height} modifier {:#x} stride {} via {path:?} -> {}: {count} of {} pixels wrong {first:?}",
        u64::from(client.format().modifier),
        client.strides().next().unwrap(),
        to.node,
        width * height,
    );
    (count, spent)
}

/// The tiled modifiers `gpu` renders to, its vendor's, compression ones left out: what Mesa
/// and NVIDIA's EGL pick for a window on their own GPU.
fn tiled_modifiers(gpu: &Gpu) -> Vec<Modifier> {
    own_modifiers(gpu)
}

/// Every pair of the two GPUs, at awkward sizes, through the path `foreign_buffer::path`
/// picks: each pixel lands where the client drew it.
#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_pattern_every_buffer_is_drawn_exactly_on_both_gpus() {
    use foreign_buffer::{Vendor, linear_plane, path};
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    let mut wrong = Vec::new();
    for (width, height) in AWKWARD_SIZES {
        let intel_tiled = tiled_modifiers(&intel);
        let nvidia_tiled = tiled_modifiers(&nvidia);
        let cases = [
            (
                "intel LINEAR",
                gpu_pattern_buffer(&mut intel, &[Modifier::Linear], width, height),
                true,
            ),
            (
                "intel tiled",
                gpu_pattern_buffer(&mut intel, &intel_tiled, width, height),
                true,
            ),
            (
                "nvidia tiled",
                gpu_pattern_buffer(&mut nvidia, &nvidia_tiled, width, height),
                false,
            ),
            (
                "nvidia LINEAR",
                Some(cpu_pattern_buffer(&mut nvidia, width, height)),
                false,
            ),
        ];
        for (what, client, intel_owns) in cases {
            let client = client.unwrap_or_else(|| panic!("{what} {width}x{height} was not made"));
            let (owner, target, owner_vendor, target_vendor) = if intel_owns {
                (&mut intel, &mut nvidia, Vendor::Intel, Vendor::Nvidia)
            } else {
                (&mut nvidia, &mut intel, Vendor::Nvidia, Vendor::Intel)
            };
            let chosen = path(
                Some(owner_vendor),
                false,
                target_vendor,
                linear_plane(&client),
            );
            let count = match chosen {
                CopyPath::Direct => probe_direct(target, &client, what),
                path => probe_copy(Some(owner), target, path, &client, what).0,
            };
            if count != 0 {
                wrong.push(format!("{what} {width}x{height} via {chosen:?}: {count}"));
            }
        }
    }
    assert!(wrong.is_empty(), "drawn wrong: {wrong:?}");
}

/// A LINEAR buffer no GPU here owns (the probe hands Intel's over as one) read by the CPU.
#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_pattern_mapped_linear_is_drawn_exactly_on_nvidia() {
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    for (width, height) in AWKWARD_SIZES {
        let client = gpu_pattern_buffer(&mut intel, &[Modifier::Linear], width, height).unwrap();
        let (count, _) = probe_copy(
            None,
            &mut nvidia,
            CopyPath::Mapped,
            &client,
            "intel LINEAR mapped",
        );
        assert_eq!(count, 0, "{width}x{height} mapped");
    }
}

/// What a copy costs per commit, whole buffer and a damaged strip, after a warm-up.
#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_copy_cost() {
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    for (width, height) in [(2560, 1440), (540, 210)] {
        let intel_tiled = tiled_modifiers(&intel);
        let nvidia_tiled = tiled_modifiers(&nvidia);
        let intel_buffer = gpu_pattern_buffer(&mut intel, &intel_tiled, width, height).unwrap();
        let nvidia_buffer = gpu_pattern_buffer(&mut nvidia, &nvidia_tiled, width, height).unwrap();
        let strip = [Rectangle::<i32, smithay::utils::Buffer>::new(
            (0, 0).into(),
            (width, 40.min(height)).into(),
        )];
        for (path, client, intel_owns) in [
            (CopyPath::Readback, &nvidia_buffer, false),
            (CopyPath::Readback, &intel_buffer, true),
        ] {
            let (owner, target) = if intel_owns {
                (&mut intel, &mut nvidia)
            } else {
                (&mut nvidia, &mut intel)
            };
            for damage in [None, Some(&strip[..])] {
                let mut copy = None;
                let mut times = Vec::new();
                for _ in 0..12 {
                    let started = std::time::Instant::now();
                    let next = foreign_buffer::copy_for_probe(
                        Some(&mut owner.renderer),
                        &mut target.renderer,
                        path,
                        client,
                        if copy.is_some() { damage } else { None },
                        copy.take(),
                    )
                    .unwrap();
                    times.push(started.elapsed().as_secs_f64() * 1000.0);
                    copy = Some(next);
                }
                let mut steady = times[2..].to_vec();
                steady.sort_by(f64::total_cmp);
                eprintln!(
                    "{} -> {} {path:?} {width}x{height} {}: median {:.2} ms, worst {:.2} ms",
                    owner.node,
                    target.node,
                    if damage.is_some() {
                        "40-row damage"
                    } else {
                        "whole buffer"
                    },
                    steady[steady.len() / 2],
                    steady[steady.len() - 1],
                );
            }
        }
    }
}

/// Intel importing an NVIDIA-allocated buffer, without drawing it, is what `dmabuf_imported`
/// would do if it asked Intel first.
#[test]
#[ignore = "needs an Intel and an NVIDIA render node; draws offscreen only"]
fn cross_gpu_intel_import_of_an_nvidia_buffer_without_drawing() {
    let Some((mut intel, mut nvidia)) = gpus() else {
        return;
    };
    let client = cpu_pattern_buffer(&mut nvidia, 193, 263);
    let imported = intel.renderer.import_dmabuf(&client, None).is_ok();
    eprintln!("intel imports nvidia LINEAR: {imported}");
}
