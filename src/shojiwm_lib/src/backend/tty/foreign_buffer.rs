//! Client buffers drawn on an output whose GPU did not allocate them.
//!
//! Each output is composited by the GPU that drives it, and a client renders on whichever
//! GPU it picked. Importing the other GPU's dmabuf directly is wrong on the hybrid laptops
//! this runs on (Intel Arrow Lake with i915, NVIDIA RTX 5070 with the proprietary 620
//! userspace), measured by `cross_gpu_import_tests`:
//!
//! - NVIDIA's EGL import of an Intel LINEAR buffer takes the pitch rounded down to a multiple
//!   of 32 bytes and still succeeds, so a buffer whose width is not a multiple of 8 pixels
//!   (Mesa's LINEAR pitch is width * 4) is drawn sheared, one row drifting per line.
//! - NVIDIA refuses Intel's tiled modifiers, and Intel refuses NVIDIA's.
//! - Intel's Mesa (iris) aborts the process when it draws a texture imported from an
//!   NVIDIA-allocated buffer, LINEAR included: the execbuf keeps failing with ENOMEM.
//!
//! So between Intel and NVIDIA the buffer's own GPU, which always imports what it allocated,
//! draws it into a LINEAR buffer Intel's GBM allocates at a pitch NVIDIA reads, and the
//! output's GPU draws that into a texture of its own (`Shared`), each GPU waiting on the
//! other's fence. Intel allocates it in both directions: iris never draws a buffer NVIDIA
//! allocated, while NVIDIA renders into and samples Intel's. Should that buffer not allocate,
//! import or read back the same on both GPUs, the surface falls back to drawing on its own
//! GPU, reading back and uploading (`Readback`), as other GPU pairs always do. A LINEAR buffer
//! from a device no GPU here drove is read through a CPU mapping (`Mapped`) where NVIDIA would
//! misread its pitch. The copy is kept per surface and GPU, redone on commit for the damage
//! only, and handed to smithay's surface state as that renderer's texture, so every render
//! element path draws it unchanged.

use std::{
    collections::HashMap,
    os::fd::AsRawFd,
    sync::Mutex,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::{
            Buffer as _, Fourcc, Modifier,
            dmabuf::{AsDmabuf, Dmabuf, DmabufFlags, DmabufMappingMode, DmabufSyncFlags},
            format::has_alpha,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{DrmDeviceFd, DrmNode},
        renderer::{
            Bind, Color32F, ContextId, DebugFlags, ExportMem, Frame, ImportDma, ImportMem,
            Offscreen, Renderer, RendererSuper, TextureFilter,
            gles::{GlesError, GlesFrame, GlesMapping, GlesRenderer, GlesTarget, GlesTexture},
            sync::SyncPoint,
            utils::{CommitCounter, RendererSurfaceStateUserData, import_surface},
        },
    },
    reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    utils::{Buffer as BufferCoord, Physical, Rectangle, Size, Transform},
    wayland::compositor::SurfaceData,
};

/// The GPU families whose import quirks are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Vendor {
    Intel,
    Nvidia,
    Other,
}

impl Vendor {
    pub(crate) fn of_driver(driver: Option<&str>) -> Self {
        match driver {
            Some("i915" | "xe") => Self::Intel,
            Some("nvidia") => Self::Nvidia,
            _ => Self::Other,
        }
    }
}

/// How a client buffer reaches the renderer of the output it is drawn on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Path {
    /// The renderer imports the client's dmabuf itself.
    Direct,
    /// The owner GPU draws it into a LINEAR buffer both GPUs import; the target draws that.
    Shared,
    /// The owner GPU draws it and reads it back; the target uploads the pixels.
    Readback,
    /// The CPU reads the LINEAR buffer through a mapping; the target uploads the pixels.
    Mapped,
}

/// The one plane of a single-plane LINEAR buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinearPlane {
    pub pitch: u32,
    pub offset: u32,
}

/// NVIDIA's EGL import keeps a LINEAR pitch only when it is a multiple of this.
const NVIDIA_LINEAR_PITCH_ALIGN: u32 = 32;

/// The path for a buffer `owner` allocated (None: no GPU here) drawn by `target`.
/// `linear` is the buffer's plane when it is one LINEAR plane.
pub(crate) fn path(
    owner: Option<Vendor>,
    same_gpu: bool,
    target: Vendor,
    linear: Option<LinearPlane>,
) -> Path {
    let nvidia_reads_pitch = |plane: LinearPlane| {
        plane.pitch.is_multiple_of(NVIDIA_LINEAR_PITCH_ALIGN)
            && plane.offset.is_multiple_of(NVIDIA_LINEAR_PITCH_ALIGN)
    };
    if same_gpu {
        return Path::Direct;
    }
    match (owner, target) {
        (None, Vendor::Nvidia) => match linear {
            Some(plane) if !nvidia_reads_pitch(plane) => Path::Mapped,
            _ => Path::Direct,
        },
        (None, _) => Path::Direct,
        (Some(Vendor::Intel), Vendor::Nvidia) => match linear {
            Some(plane) if nvidia_reads_pitch(plane) => Path::Direct,
            _ => Path::Shared,
        },
        (Some(_), _) => Path::Readback,
    }
}

/// The width a shared buffer is allocated at. NVIDIA reads a LINEAR pitch correctly only at
/// a multiple of `NVIDIA_LINEAR_PITCH_ALIGN` bytes; padding to 16 pixels (64 bytes) keeps it
/// there whatever Mesa adds.
fn shared_width(width: i32) -> i32 {
    const PIXELS: i32 = 16;
    (width + PIXELS - 1) / PIXELS * PIXELS
}

/// The GPU that exported a dmabuf, from the exporter name the kernel gives it
/// (`/proc/self/fdinfo`'s `exp_name`). i915 names its own exports; nvidia-drm, xe and
/// amdgpu go through the DRM core's helper, named `drm`, so a `drm` buffer belongs to the one
/// GPU here that is not i915, and to none when there are several.
pub(crate) fn exporter_owner<T: Copy>(exporter: &str, gpus: &[(T, Option<&str>)]) -> Option<T> {
    let only = |matches: &dyn Fn(Option<&str>) -> bool| {
        let mut found = gpus.iter().filter(|(_, driver)| matches(*driver));
        match (found.next(), found.next()) {
            (Some((gpu, _)), None) => Some(*gpu),
            _ => None,
        }
    };
    match exporter {
        "drm" => only(&|driver| driver != Some("i915")),
        name => only(&|driver| driver == Some(name)),
    }
}

/// The `exp_name` of the dmabuf behind `dmabuf`'s first plane.
pub(crate) fn exporter_name(dmabuf: &Dmabuf) -> Option<String> {
    let fd = dmabuf.handles().next()?.as_raw_fd();
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("exp_name:"))
        .map(|name| name.trim().to_owned())
}

pub(crate) fn linear_plane(dmabuf: &Dmabuf) -> Option<LinearPlane> {
    (dmabuf.format().modifier == Modifier::Linear && dmabuf.num_planes() == 1).then(|| {
        LinearPlane {
            pitch: dmabuf.strides().next().unwrap_or(0),
            offset: dmabuf.offsets().next().unwrap_or(0),
        }
    })
}

/// The format the copy is kept in: 8 bits a channel, with alpha when the client's has it. A
/// mapped buffer keeps its own, which has to be one of the four 8-bit RGB layouts.
fn copy_format(code: Fourcc, path: Path) -> Option<Fourcc> {
    match path {
        Path::Mapped => matches!(
            code,
            Fourcc::Argb8888 | Fourcc::Xrgb8888 | Fourcc::Abgr8888 | Fourcc::Xbgr8888
        )
        .then_some(code),
        _ if has_alpha(code) => Some(Fourcc::Abgr8888),
        _ => Some(Fourcc::Xbgr8888),
    }
}

/// The copy of one surface's buffer kept for one target GPU.
pub(crate) struct GpuCopy {
    owner: Option<DrmNode>,
    size: Size<i32, BufferCoord>,
    format: Fourcc,
    path: Path,
    /// The commit the texture holds; damage since it is what the next copy redraws.
    commit: Option<CommitCounter>,
    /// On the target GPU.
    texture: GlesTexture,
    /// On the owner GPU (`Readback`): what it drew, read back from.
    owner_texture: Option<GlesTexture>,
    /// CPU side, a whole buffer of the copy's format (`Readback`, `Mapped`).
    pixels: Vec<u8>,
    /// The buffer both GPUs import (`Shared`).
    shared: Option<SharedBuffer>,
    /// A read the owner queued when the client committed (`Readback`).
    queued: Option<QueuedRead>,
    /// What `gpu_memory` counts for this copy.
    bytes: u64,
}

impl Drop for GpuCopy {
    fn drop(&mut self) {
        crate::backend::gpu_memory::cross_gpu_copy_freed(self.bytes);
    }
}

/// The owner's read of a commit's damage, queued at commit so the frame that uploads it
/// finds it done.
struct QueuedRead {
    /// The commit it reads, and the one the copy held when it was queued: the damage between.
    commit: CommitCounter,
    since: Option<CommitCounter>,
    region: Rectangle<i32, BufferCoord>,
    mapping: GlesMapping,
}

/// A LINEAR buffer Intel's GBM allocated, which the owner GPU draws the client's buffer into
/// and the target GPU draws from.
struct SharedBuffer {
    /// At `shared_width`: what the owner binds.
    padded: Dmabuf,
    /// The same plane at the client's size: what the target imports.
    narrowed: Dmabuf,
    /// The target's last draw from it, which the owner's next draw into it waits for.
    read: Option<SyncPoint>,
}

/// Every copy of one surface, by target GPU. Lives in the surface's data map, so it goes
/// with the surface.
#[derive(Default)]
pub(crate) struct SurfaceCopies(Mutex<Copies>);

#[derive(Default)]
struct Copies {
    by_target: HashMap<DrmNode, GpuCopy>,
    /// Targets a shared buffer failed for: the surface is read back for them instead.
    unshared: std::collections::HashSet<DrmNode>,
}

fn whole(size: Size<i32, BufferCoord>) -> Rectangle<i32, BufferCoord> {
    Rectangle::from_size(size)
}

fn to_physical(rect: Rectangle<i32, BufferCoord>) -> Rectangle<i32, Physical> {
    Rectangle::new(
        (rect.loc.x, rect.loc.y).into(),
        (rect.size.w, rect.size.h).into(),
    )
}

fn bounding(rects: &[Rectangle<i32, BufferCoord>]) -> Option<Rectangle<i32, BufferCoord>> {
    rects.iter().copied().reduce(|a, b| a.merge(b))
}

/// Draws `source` into `target` 1:1 over `damage`, replacing what was there.
fn draw_replacing(
    renderer: &mut GlesRenderer,
    target: &mut GlesTarget<'_>,
    size: Size<i32, BufferCoord>,
    source: &GlesTexture,
    damage: &[Rectangle<i32, Physical>],
) -> Result<SyncPoint, GlesError> {
    let output: Size<i32, Physical> = (size.w, size.h).into();
    let mut frame = renderer.render(target, output, Transform::Normal)?;
    frame.clear(Color32F::TRANSPARENT, damage)?;
    let full = Rectangle::from_size(output);
    frame.render_texture_from_to(
        source,
        Rectangle::from_size((size.w as f64, size.h as f64).into()),
        full,
        damage,
        &[],
        Transform::Normal,
        1.0,
        None,
        &[],
    )?;
    frame.finish()
}

/// The bytes a copy of a client buffer `size` takes, or `None` for a size no
/// GPU here holds as one texture: the client names the size.
fn copy_bytes(size: Size<i32, BufferCoord>) -> Option<usize> {
    const MAX_SIDE: i32 = 16384;
    if size.w <= 0 || size.h <= 0 || size.w > MAX_SIDE || size.h > MAX_SIDE {
        return None;
    }
    (size.w as usize).checked_mul(size.h as usize)?.checked_mul(4)
}

impl GpuCopy {
    fn new(
        target: &mut GlesRenderer,
        owner: Option<DrmNode>,
        path: Path,
        size: Size<i32, BufferCoord>,
        format: Fourcc,
    ) -> Result<Self, GlesError> {
        let bytes = copy_bytes(size).ok_or(GlesError::UnexpectedSize)?;
        let texture = target.import_memory(
            &vec![0; bytes],
            format,
            size,
            false,
        )?;
        crate::backend::gpu_memory::cross_gpu_copy_made(bytes as u64);
        Ok(Self {
            owner,
            size,
            format,
            path,
            commit: None,
            texture,
            owner_texture: None,
            pixels: Vec::new(),
            shared: None,
            queued: None,
            bytes: bytes as u64,
        })
    }

    /// A `Shared` copy: the buffer allocated by `allocator` (Intel's GBM), bound by the owner
    /// and imported by the target once, and the target's own texture.
    fn new_shared(
        owner_renderer: &mut GlesRenderer,
        target: &mut GlesRenderer,
        allocator: &GbmDevice<DrmDeviceFd>,
        owner: Option<DrmNode>,
        size: Size<i32, BufferCoord>,
        format: Fourcc,
    ) -> Result<Self, GlesError> {
        let bytes = copy_bytes(size).ok_or(GlesError::UnexpectedSize)?;
        let width = shared_width(size.w);
        let code = if has_alpha(format) {
            Fourcc::Argb8888
        } else {
            Fourcc::Xrgb8888
        };
        let flags = GbmBufferFlags::RENDERING | GbmBufferFlags::LINEAR;
        let buffer = GbmAllocator::new(allocator.clone(), flags)
            .create_buffer_with_flags(
                width as u32,
                size.h as u32,
                code,
                &[Modifier::Linear],
                flags,
            )
            .map_err(|_| GlesError::FramebufferBindingError)?;
        let exported = buffer
            .export()
            .map_err(|_| GlesError::FramebufferBindingError)?;
        let (Some(fd), Some(pitch), Some(offset)) = (
            exported.handles().next(),
            exported.strides().next(),
            exported.offsets().next(),
        ) else {
            return Err(GlesError::UnsupportedPixelLayout);
        };
        if !pitch.is_multiple_of(NVIDIA_LINEAR_PITCH_ALIGN)
            || !offset.is_multiple_of(NVIDIA_LINEAR_PITCH_ALIGN)
        {
            return Err(GlesError::UnsupportedPixelLayout);
        }
        // GBM exports a buffer made with the LINEAR flag as INVALID, which NVIDIA reads as
        // its own block linear layout, so both are named LINEAR.
        let plane = |w: i32| -> Result<Dmabuf, GlesError> {
            let mut builder =
                Dmabuf::builder((w, size.h), code, Modifier::Linear, DmabufFlags::empty());
            builder.add_plane(
                fd.try_clone_to_owned()
                    .map_err(|_| GlesError::UnsupportedPixelLayout)?,
                offset,
                pitch,
            );
            builder.build().ok_or(GlesError::UnsupportedPixelLayout)
        };
        let mut padded = plane(width)?;
        let narrowed = plane(size.w)?;
        drop(owner_renderer.bind(&mut padded)?);
        target.import_dmabuf(&narrowed, None)?;
        let texture: GlesTexture = Offscreen::create_buffer(target, format, size)?;
        let held = bytes as u64 + u64::from(pitch) * size.h as u64;
        crate::backend::gpu_memory::cross_gpu_copy_made(held);
        Ok(Self {
            owner,
            size,
            format,
            path: Path::Shared,
            commit: None,
            texture,
            owner_texture: None,
            pixels: Vec::new(),
            shared: Some(SharedBuffer {
                padded,
                narrowed,
                read: None,
            }),
            queued: None,
            bytes: held,
        })
    }

    fn fits(
        &self,
        owner: Option<DrmNode>,
        path: Path,
        size: Size<i32, BufferCoord>,
        format: Fourcc,
    ) -> bool {
        self.owner == owner && self.path == path && self.size == size && self.format == format
    }

    /// Redraws `damage` (buffer coordinates) of `client` into the copy.
    pub(crate) fn update(
        &mut self,
        owner: Option<&mut GlesRenderer>,
        target: &mut GlesRenderer,
        client: &Dmabuf,
        damage: &[Rectangle<i32, BufferCoord>],
        commit: CommitCounter,
    ) -> Result<(), GlesError> {
        let damage = damage
            .iter()
            .filter_map(|rect| rect.intersection(whole(self.size)))
            .collect::<Vec<_>>();
        if damage.is_empty() {
            return Ok(());
        }
        match (self.path, owner) {
            (Path::Shared, Some(owner)) => self.through_shared(owner, target, client, &damage),
            (Path::Readback, Some(owner)) => {
                self.read_back(owner, target, client, &damage, commit)
            }
            (Path::Mapped, None) => self.map(target, client, &damage),
            _ => Err(GlesError::UnsupportedPixelLayout),
        }
    }

    /// The owner draws `damage` of `client` into the shared buffer, and the target, once the
    /// owner's fence has signalled, draws the same damage of it into its own texture. Neither
    /// waits on the CPU where both drivers export and import native fences.
    fn through_shared(
        &mut self,
        owner: &mut GlesRenderer,
        target: &mut GlesRenderer,
        client: &Dmabuf,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<(), GlesError> {
        let shared = self
            .shared
            .as_mut()
            .ok_or(GlesError::UnsupportedPixelLayout)?;
        if let Some(read) = shared.read.take() {
            owner.wait(&read)?;
        }
        let source = owner.import_dmabuf(client, None)?;
        let physical = damage.iter().copied().map(to_physical).collect::<Vec<_>>();
        let written = {
            let mut framebuffer = owner.bind(&mut shared.padded)?;
            draw_replacing(owner, &mut framebuffer, self.size, &source, &physical)?
        };
        target.wait(&written)?;
        let imported = target.import_dmabuf(&shared.narrowed, None)?;
        let mut texture = self.texture.clone();
        let mut framebuffer = target.bind(&mut texture)?;
        shared.read = Some(draw_replacing(
            target,
            &mut framebuffer,
            self.size,
            &imported,
            &physical,
        )?);
        Ok(())
    }

    /// Whether the target's texture holds what the owner drew, compared over the last rows,
    /// where a misread pitch has drifted furthest. Blocks on both GPUs, so it runs once.
    fn shared_matches(
        &mut self,
        owner: &mut GlesRenderer,
        target: &mut GlesRenderer,
    ) -> Result<bool, GlesError> {
        let shared = self
            .shared
            .as_mut()
            .ok_or(GlesError::UnsupportedPixelLayout)?;
        let rows = self.size.h.min(64);
        let region = Rectangle::new((0, self.size.h - rows).into(), (self.size.w, rows).into());
        let mut texture = self.texture.clone();
        let framebuffer = target.bind(&mut texture)?;
        let mapping = target.copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)?;
        let drawn = target.map_texture(&mapping)?.to_vec();
        drop(framebuffer);
        let framebuffer = owner.bind(&mut shared.padded)?;
        let mapping = owner.copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)?;
        let written = owner.map_texture(&mapping)?;
        // An opaque buffer's fourth byte is undefined.
        let opaque = !has_alpha(self.format);
        Ok(drawn.len() == written.len()
            && drawn
                .as_chunks::<4>()
                .0
                .iter()
                .zip(written.as_chunks::<4>().0)
                .all(|(a, b)| a[..3] == b[..3] && (opaque || a[3] == b[3])))
    }

    /// The owner draws `damage` of `client` and queues the read of its bounding box into a
    /// pixel buffer, flushed so the GPU starts on it; mapping it later waits only for what is
    /// left of the read.
    fn queue_read(
        &mut self,
        owner: &mut GlesRenderer,
        client: &Dmabuf,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<(Rectangle<i32, BufferCoord>, GlesMapping), GlesError> {
        let source = owner.import_dmabuf(client, None)?;
        if self.owner_texture.is_none() {
            self.owner_texture = Some(Offscreen::<GlesTexture>::create_buffer(
                owner,
                self.format,
                self.size,
            )?);
            let bytes = crate::backend::gpu_memory::texture_bytes(
                self.size.w,
                self.size.h,
                Some(self.format),
            );
            self.bytes += bytes;
            crate::backend::gpu_memory::cross_gpu_copy_made(bytes);
        }
        let mut drawn = self
            .owner_texture
            .clone()
            .expect("owner texture was just made");
        let region = bounding(damage).expect("damage is not empty");
        let physical = damage.iter().copied().map(to_physical).collect::<Vec<_>>();
        let mut framebuffer = owner.bind(&mut drawn)?;
        // The read below is ordered after the draw in the same context.
        let _ = draw_replacing(owner, &mut framebuffer, self.size, &source, &physical)?;
        let mapping = owner.copy_framebuffer(&framebuffer, region, self.format)?;
        drop(framebuffer);
        owner.with_context(|gl| unsafe { gl.Flush() })?;
        Ok((region, mapping))
    }

    fn read_back(
        &mut self,
        owner: &mut GlesRenderer,
        target: &mut GlesRenderer,
        client: &Dmabuf,
        damage: &[Rectangle<i32, BufferCoord>],
        commit: CommitCounter,
    ) -> Result<(), GlesError> {
        let queued = self
            .queued
            .take()
            .filter(|queued| queued.commit == commit && queued.since == self.commit);
        let (region, mapping) = match queued {
            Some(queued) => (queued.region, queued.mapping),
            None => self.queue_read(owner, client, damage)?,
        };
        let bytes = owner.map_texture(&mapping)?;
        self.upload(target, region, bytes, region.size.w as usize * 4)
    }

    fn map(
        &mut self,
        target: &mut GlesRenderer,
        client: &Dmabuf,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<(), GlesError> {
        let plane = linear_plane(client).ok_or(GlesError::UnsupportedPixelLayout)?;
        let mapping = client
            .map_plane(0, DmabufMappingMode::READ)
            .map_err(|_| GlesError::MappingError)?;
        let region = bounding(damage).expect("damage is not empty");
        let pitch = plane.pitch as usize;
        let row = region.size.w as usize * 4;
        let start = region.loc.y as usize * pitch + region.loc.x as usize * 4;
        let end = start + (region.size.h as usize - 1) * pitch + row;
        if end > mapping.length() {
            return Err(GlesError::UnexpectedSize);
        }
        // The plane's offset is the mapping's start (`map_plane`).
        let mapped =
            unsafe { std::slice::from_raw_parts(mapping.ptr() as *const u8, mapping.length()) };
        client
            .sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ)
            .map_err(|_| GlesError::MappingError)?;
        let result = self.upload(target, region, &mapped[start..end], pitch);
        let _ = client.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::READ);
        result
    }

    /// Puts `region`'s rows (`pitch` bytes apart in `rows`) into the target's texture.
    fn upload(
        &mut self,
        target: &mut GlesRenderer,
        region: Rectangle<i32, BufferCoord>,
        rows: &[u8],
        pitch: usize,
    ) -> Result<(), GlesError> {
        let width = self.size.w as usize * 4;
        self.pixels.resize(width * self.size.h as usize, 0);
        let row = region.size.w as usize * 4;
        for y in 0..region.size.h as usize {
            let to = (region.loc.y as usize + y) * width + region.loc.x as usize * 4;
            self.pixels[to..to + row].copy_from_slice(&rows[y * pitch..y * pitch + row]);
        }
        target.update_memory(&self.texture, &self.pixels, region)
    }
}

/// A renderer whose import of a surface's buffer is the copy already made, so smithay's
/// surface state keeps it as `target`'s texture for this commit.
#[derive(Debug)]
struct CopiedImport<'a> {
    target: &'a mut GlesRenderer,
    texture: GlesTexture,
}

impl RendererSuper for CopiedImport<'_> {
    type Error = GlesError;
    type TextureId = GlesTexture;
    type Framebuffer<'buffer> = GlesTarget<'buffer>;
    type Frame<'frame, 'buffer>
        = GlesFrame<'frame, 'buffer>
    where
        'buffer: 'frame,
        Self: 'frame;
}

impl Renderer for CopiedImport<'_> {
    fn context_id(&self) -> ContextId<GlesTexture> {
        self.target.context_id()
    }
    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), GlesError> {
        self.target.downscale_filter(filter)
    }
    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), GlesError> {
        self.target.upscale_filter(filter)
    }
    fn set_debug_flags(&mut self, flags: DebugFlags) {
        self.target.set_debug_flags(flags)
    }
    fn debug_flags(&self) -> DebugFlags {
        self.target.debug_flags()
    }
    fn render<'frame, 'buffer>(
        &'frame mut self,
        framebuffer: &'frame mut GlesTarget<'buffer>,
        output_size: Size<i32, Physical>,
        dst_transform: Transform,
    ) -> Result<GlesFrame<'frame, 'buffer>, GlesError>
    where
        'buffer: 'frame,
    {
        self.target.render(framebuffer, output_size, dst_transform)
    }
    fn wait(&mut self, sync: &SyncPoint) -> Result<(), GlesError> {
        self.target.wait(sync)
    }
}

impl smithay::backend::renderer::ImportAll for CopiedImport<'_> {
    fn import_buffer(
        &mut self,
        _buffer: &WlBuffer,
        _surface: Option<&SurfaceData>,
        _damage: &[Rectangle<i32, BufferCoord>],
    ) -> Option<Result<GlesTexture, GlesError>> {
        Some(Ok(self.texture.clone()))
    }
}

/// The GPUs one prepare pass can use.
pub(crate) struct Gpus<'a> {
    pub target_node: DrmNode,
    pub target_vendor: Vendor,
    pub target: &'a mut GlesRenderer,
    pub target_gbm: &'a GbmDevice<DrmDeviceFd>,
    /// Every other GPU.
    pub others: Vec<OtherGpu<'a>>,
}

pub(crate) struct OtherGpu<'a> {
    pub node: DrmNode,
    pub vendor: Vendor,
    pub renderer: &'a mut GlesRenderer,
    pub gbm: &'a GbmDevice<DrmDeviceFd>,
}

/// What a prepare pass did, for the log and the probes.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Prepared {
    pub copies: u32,
    pub failures: u32,
    pub spent: Duration,
}

/// Makes the target GPU's texture for `states`' surface when its current buffer is one the
/// target cannot import exactly. A surface whose texture for the target is already there for
/// its commit costs a lookup.
pub(crate) fn prepare_surface(gpus: &mut Gpus<'_>, states: &SurfaceData, prepared: &mut Prepared) {
    let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else {
        return;
    };
    let context = gpus.target.context_id();
    let (dmabuf, commit, damage) = {
        let data = data.lock().unwrap();
        if data.texture::<GlesTexture>(context.clone()).is_some() {
            return;
        }
        let Some(dmabuf) = data
            .buffer()
            .and_then(|buffer| smithay::wayland::dmabuf::get_dmabuf(buffer).ok())
            .cloned()
        else {
            return;
        };
        let commit = data.current_commit();
        let last = states.data_map.get::<SurfaceCopies>().and_then(|copies| {
            copies
                .0
                .lock()
                .unwrap()
                .by_target
                .get(&gpus.target_node)
                .and_then(|copy| copy.commit)
        });
        let damage = data.damage_since(last).to_vec();
        (dmabuf, commit, damage)
    };
    let owner_node = dmabuf.node();
    let owner = owner_node.and_then(|node| gpus.others.iter().position(|gpu| gpu.node == node));
    let owner_vendor = owner.map(|index| gpus.others[index].vendor);
    let chosen = path(
        owner_vendor,
        owner_node == Some(gpus.target_node),
        gpus.target_vendor,
        linear_plane(&dmabuf),
    );
    if chosen == Path::Direct {
        return;
    }
    let started = Instant::now();
    let size: Size<i32, BufferCoord> = (dmabuf.width() as i32, dmabuf.height() as i32).into();
    let copies = states
        .data_map
        .get_or_insert_threadsafe(SurfaceCopies::default);
    let mut copies = copies.0.lock().unwrap();
    let target_node = gpus.target_node;
    let path = match chosen {
        Path::Shared if copies.unshared.contains(&target_node) => Path::Readback,
        path => path,
    };
    let Some(format) = copy_format(dmabuf.format().code, path) else {
        return;
    };
    let (mut owner_renderer, owner_gbm) = match owner {
        Some(index) => {
            let gpu = &mut gpus.others[index];
            (Some(&mut *gpu.renderer), Some(gpu.gbm))
        }
        None => (None, None),
    };
    let allocator = match owner_vendor {
        Some(Vendor::Intel) => owner_gbm,
        _ => Some(gpus.target_gbm),
    };
    let request = |path, format| CopyRequest {
        target_node,
        owner_node,
        path,
        size,
        format,
        commit,
        damage: damage.clone(),
    };
    let mut result = copy_into(
        &mut copies.by_target,
        request(path, format),
        owner_renderer.as_deref_mut(),
        gpus.target,
        allocator,
        &dmabuf,
    );
    let mut path = path;
    if let Err(error) = &result
        && path == Path::Shared
    {
        tracing::warn!(?owner_node, target = ?target_node, ?error, "a buffer shared with another GPU failed for this surface; reading it back instead");
        copies.unshared.insert(target_node);
        path = Path::Readback;
        result = match copy_format(dmabuf.format().code, path) {
            Some(format) => copy_into(
                &mut copies.by_target,
                request(path, format),
                owner_renderer,
                gpus.target,
                allocator,
                &dmabuf,
            ),
            None => Err(GlesError::UnsupportedPixelLayout),
        };
    }
    match result {
        Ok(texture) => {
            drop(copies);
            let mut import = CopiedImport {
                target: &mut *gpus.target,
                texture,
            };
            let _ = import_surface(&mut import, states);
            prepared.copies += 1;
        }
        Err(error) => {
            copies.by_target.remove(&target_node);
            prepared.failures += 1;
            tracing::warn!(?path, ?owner_node, target = ?target_node, ?error, "copying a client buffer for another GPU failed");
        }
    }
    prepared.spent += started.elapsed();
}

/// Queues the owner GPU's read of `states`' new commit for every GPU its surface is read
/// back for, so the frames that upload it do not wait on the draw and the read. A surface no
/// other GPU has shown yet is left to its first frame.
pub(crate) fn queue_readbacks(owners: &mut [(DrmNode, &mut GlesRenderer)], states: &SurfaceData) {
    let Some(copies) = states.data_map.get::<SurfaceCopies>() else {
        return;
    };
    let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else {
        return;
    };
    let data = data.lock().unwrap();
    let Some(dmabuf) = data
        .buffer()
        .and_then(|buffer| smithay::wayland::dmabuf::get_dmabuf(buffer).ok())
    else {
        return;
    };
    let Some(owner_node) = dmabuf.node() else {
        return;
    };
    let Some((_, owner)) = owners.iter_mut().find(|(node, _)| *node == owner_node) else {
        return;
    };
    let size: Size<i32, BufferCoord> = (dmabuf.width() as i32, dmabuf.height() as i32).into();
    let commit = data.current_commit();
    let mut copies = copies.0.lock().unwrap();
    for copy in copies.by_target.values_mut() {
        if copy.path != Path::Readback
            || copy.owner != Some(owner_node)
            || copy.size != size
            || copy.commit.is_none()
            || copy.commit == Some(commit)
        {
            continue;
        }
        let damage = data
            .damage_since(copy.commit)
            .iter()
            .filter_map(|rect| rect.intersection(whole(size)))
            .collect::<Vec<_>>();
        if damage.is_empty() {
            continue;
        }
        match copy.queue_read(owner, dmabuf, &damage) {
            Ok((region, mapping)) => {
                copy.queued = Some(QueuedRead {
                    commit,
                    since: copy.commit,
                    region,
                    mapping,
                })
            }
            Err(error) => tracing::debug!(?error, "queueing a cross-GPU read failed"),
        }
    }
}

struct CopyRequest<K> {
    target_node: K,
    owner_node: Option<DrmNode>,
    path: Path,
    size: Size<i32, BufferCoord>,
    format: Fourcc,
    commit: CommitCounter,
    damage: Vec<Rectangle<i32, BufferCoord>>,
}

/// Brings the copy in `copies` for the request's target up to its commit, made anew when the
/// buffer's owner, path, size or format changed, and returns its texture. A new shared copy
/// is checked once against what the owner drew; a mismatch is an error.
fn copy_into<K: Copy + Eq + std::hash::Hash>(
    copies: &mut HashMap<K, GpuCopy>,
    request: CopyRequest<K>,
    mut owner: Option<&mut GlesRenderer>,
    target: &mut GlesRenderer,
    allocator: Option<&GbmDevice<DrmDeviceFd>>,
    dmabuf: &Dmabuf,
) -> Result<GlesTexture, GlesError> {
    let CopyRequest {
        target_node,
        owner_node,
        path,
        size,
        format,
        commit,
        damage,
    } = request;
    let previous = copies.get(&target_node);
    let fresh = !previous.is_some_and(|copy| copy.fits(owner_node, path, size, format));
    // A resize keeps a pair already checked.
    let check = fresh && path == Path::Shared && !previous.is_some_and(|copy| copy.path == path);
    if fresh {
        let copy = match (path, owner.as_deref_mut(), allocator) {
            (Path::Shared, Some(owner), Some(allocator)) => {
                GpuCopy::new_shared(owner, target, allocator, owner_node, size, format)?
            }
            (Path::Shared, ..) => return Err(GlesError::UnsupportedPixelLayout),
            _ => GpuCopy::new(target, owner_node, path, size, format)?,
        };
        copies.insert(target_node, copy);
    }
    let copy = copies
        .get_mut(&target_node)
        .expect("the copy was just made");
    let damage = if copy.commit.is_none() {
        vec![whole(size)]
    } else {
        damage
    };
    copy.update(owner.as_deref_mut(), target, dmabuf, &damage, commit)?;
    if check
        && let Some(owner) = owner
        && !copy.shared_matches(owner, target)?
    {
        return Err(GlesError::UnsupportedPixelLayout);
    }
    copy.commit = Some(commit);
    Ok(copy.texture.clone())
}

/// For the probes: `client` copied for `target` the way a surface's buffer is, `previous`
/// brought up to date when it still fits.
#[cfg(test)]
pub(crate) fn copy_for_probe(
    owner: Option<&mut GlesRenderer>,
    target: &mut GlesRenderer,
    allocator: Option<&GbmDevice<DrmDeviceFd>>,
    path: Path,
    client: &Dmabuf,
    damage: Option<&[Rectangle<i32, BufferCoord>]>,
    previous: Option<GpuCopy>,
) -> Result<GpuCopy, GlesError> {
    let size: Size<i32, BufferCoord> = (client.width() as i32, client.height() as i32).into();
    let format =
        copy_format(client.format().code, path).ok_or(GlesError::UnsupportedPixelLayout)?;
    let mut commit = previous
        .as_ref()
        .and_then(|copy| copy.commit)
        .unwrap_or_default();
    commit.increment();
    let mut copies = HashMap::new();
    if let Some(copy) = previous {
        copies.insert((), copy);
    }
    copy_into(
        &mut copies,
        CopyRequest {
            target_node: (),
            owner_node: None,
            path,
            size,
            format,
            commit,
            damage: damage.map_or_else(|| vec![whole(size)], <[_]>::to_vec),
        },
        owner,
        target,
        allocator,
        client,
    )?;
    Ok(copies.remove(&()).expect("the copy was kept"))
}

#[cfg(test)]
impl GpuCopy {
    pub(crate) fn texture(&self) -> &GlesTexture {
        &self.texture
    }

    /// The owner's read of the client's next commit over `damage` queued, as a commit queues it.
    pub(crate) fn queue_for_probe(
        &mut self,
        owner: &mut GlesRenderer,
        client: &Dmabuf,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<(), GlesError> {
        let mut commit = self.commit.unwrap_or_default();
        commit.increment();
        let (region, mapping) = self.queue_read(owner, client, damage)?;
        self.queued = Some(QueuedRead {
            commit,
            since: self.commit,
            region,
            mapping,
        });
        Ok(())
    }

    /// Blocks until the target GPU has drawn the last update of a shared copy.
    pub(crate) fn wait_drawn(&self) {
        if let Some(read) = self.shared.as_ref().and_then(|shared| shared.read.as_ref()) {
            read.wait().unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTEL: Option<Vendor> = Some(Vendor::Intel);
    const NVIDIA: Option<Vendor> = Some(Vendor::Nvidia);

    fn plane(pitch: u32) -> Option<LinearPlane> {
        Some(LinearPlane { pitch, offset: 0 })
    }

    #[test]
    fn a_buffer_on_its_own_gpu_is_imported() {
        for vendor in [Vendor::Intel, Vendor::Nvidia, Vendor::Other] {
            assert_eq!(path(Some(vendor), true, vendor, None), Path::Direct);
            assert_eq!(path(Some(vendor), true, vendor, plane(772)), Path::Direct);
        }
    }

    #[test]
    fn intel_linear_at_a_pitch_nvidia_keeps_is_imported_by_nvidia() {
        assert_eq!(
            path(INTEL, false, Vendor::Nvidia, plane(7680)),
            Path::Direct
        );
        assert_eq!(path(INTEL, false, Vendor::Nvidia, plane(800)), Path::Direct);
    }

    #[test]
    fn intel_linear_at_a_pitch_nvidia_rounds_down_is_shared_by_intel() {
        // 193 and 540 pixels wide: Mesa's tight pitch.
        assert_eq!(
            path(INTEL, false, Vendor::Nvidia, plane(772)),
            Path::Shared
        );
        assert_eq!(
            path(INTEL, false, Vendor::Nvidia, plane(2160)),
            Path::Shared
        );
        assert_eq!(
            path(
                INTEL,
                false,
                Vendor::Nvidia,
                Some(LinearPlane {
                    pitch: 7680,
                    offset: 16
                })
            ),
            Path::Shared
        );
    }

    #[test]
    fn intel_tiled_is_shared_by_intel_for_nvidia() {
        assert_eq!(path(INTEL, false, Vendor::Nvidia, None), Path::Shared);
    }

    #[test]
    fn nvidia_buffers_never_reach_intel_directly() {
        assert_eq!(path(NVIDIA, false, Vendor::Intel, None), Path::Readback);
        assert_eq!(
            path(NVIDIA, false, Vendor::Intel, plane(1024)),
            Path::Readback
        );
    }

    #[test]
    fn other_gpu_pairs_are_read_back_by_the_owner() {
        assert_eq!(
            path(Some(Vendor::Other), false, Vendor::Intel, plane(1024)),
            Path::Readback
        );
        assert_eq!(path(INTEL, false, Vendor::Other, None), Path::Readback);
    }

    #[test]
    fn a_buffer_no_gpu_here_allocated_is_mapped_only_where_nvidia_misreads_it() {
        assert_eq!(path(None, false, Vendor::Nvidia, plane(772)), Path::Mapped);
        assert_eq!(path(None, false, Vendor::Nvidia, plane(1024)), Path::Direct);
        assert_eq!(path(None, false, Vendor::Nvidia, None), Path::Direct);
        assert_eq!(path(None, false, Vendor::Intel, plane(772)), Path::Direct);
    }

    #[test]
    fn a_shared_buffer_is_wide_enough_for_a_pitch_nvidia_reads() {
        for width in [1, 193, 1366, 2559, 2560] {
            let padded = shared_width(width);
            assert!(padded >= width && padded - width < 16);
            assert!((padded as u32 * 4).is_multiple_of(NVIDIA_LINEAR_PITCH_ALIGN));
        }
    }

    #[test]
    fn exporters_name_their_gpu() {
        let hybrid = [(1, Some("i915")), (2, Some("nvidia"))];
        assert_eq!(exporter_owner("i915", &hybrid), Some(1));
        assert_eq!(exporter_owner("drm", &hybrid), Some(2));
        assert_eq!(exporter_owner("udmabuf", &hybrid), None);
        assert_eq!(exporter_owner("drm", &[(1, Some("xe"))]), Some(1));
        assert_eq!(exporter_owner("drm", &[(1, Some("amdgpu"))]), Some(1));
        assert_eq!(
            exporter_owner("drm", &[(1, Some("xe")), (2, Some("nvidia"))]),
            None
        );
        assert_eq!(
            exporter_owner("i915", &[(1, Some("xe")), (2, Some("nvidia"))]),
            None
        );
    }
}

#[cfg(test)]
mod copy_size_tests {
    use super::copy_bytes;

    #[test]
    fn a_copy_refuses_a_size_no_texture_holds() {
        assert_eq!(copy_bytes((2560, 1440).into()), Some(2560 * 1440 * 4));
        assert_eq!(copy_bytes((0, 10).into()), None);
        assert_eq!(copy_bytes((i32::MAX, i32::MAX).into()), None);
        assert_eq!(copy_bytes((16385, 1).into()), None);
    }
}
