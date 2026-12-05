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
//! So the buffer's own GPU, which always imports what it allocated, draws it and reads it back,
//! and the output's GPU uploads the pixels into a texture of its own (`Readback`). Drawing it
//! on Intel into a LINEAR buffer at a pitch NVIDIA reads instead measured twice as slow for a
//! whole 2560x1440 buffer. A LINEAR buffer from a device no GPU here drove is read through a
//! CPU mapping (`Mapped`) where NVIDIA would misread its pitch. The copy is kept per surface
//! and GPU, redone on commit for the damage only, and handed to smithay's surface state as
//! that renderer's texture, so every render element path draws it unchanged.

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
            dmabuf::{Dmabuf, DmabufMappingMode, DmabufSyncFlags},
            format::has_alpha,
        },
        drm::DrmNode,
        renderer::{
            Bind, Color32F, ContextId, DebugFlags, ExportMem, Frame, ImportDma, ImportMem,
            Offscreen, Renderer, RendererSuper, TextureFilter,
            gles::{GlesError, GlesFrame, GlesRenderer, GlesTarget, GlesTexture},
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
            _ => Path::Readback,
        },
        (Some(_), _) => Path::Readback,
    }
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
}

/// Every copy of one surface, by target GPU. Lives in the surface's data map, so it goes
/// with the surface.
#[derive(Default)]
pub(crate) struct SurfaceCopies(Mutex<HashMap<DrmNode, GpuCopy>>);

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
        Ok(Self {
            owner,
            size,
            format,
            path,
            commit: None,
            texture,
            owner_texture: None,
            pixels: Vec::new(),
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
    ) -> Result<(), GlesError> {
        let damage = damage
            .iter()
            .filter_map(|rect| rect.intersection(whole(self.size)))
            .collect::<Vec<_>>();
        if damage.is_empty() {
            return Ok(());
        }
        match (self.path, owner) {
            (Path::Readback, Some(owner)) => self.read_back(owner, target, client, &damage),
            (Path::Mapped, None) => self.map(target, client, &damage),
            _ => Err(GlesError::UnsupportedPixelLayout),
        }
    }

    fn read_back(
        &mut self,
        owner: &mut GlesRenderer,
        target: &mut GlesRenderer,
        client: &Dmabuf,
        damage: &[Rectangle<i32, BufferCoord>],
    ) -> Result<(), GlesError> {
        let source = owner.import_dmabuf(client, None)?;
        if self.owner_texture.is_none() {
            self.owner_texture = Some(Offscreen::<GlesTexture>::create_buffer(
                owner,
                self.format,
                self.size,
            )?);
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
    /// Every other GPU: node, vendor and renderer.
    pub others: Vec<(DrmNode, Vendor, &'a mut GlesRenderer)>,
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
                .get(&gpus.target_node)
                .and_then(|copy| copy.commit)
        });
        let damage = data.damage_since(last).to_vec();
        (dmabuf, commit, damage)
    };
    let owner_node = dmabuf.node();
    let owner =
        owner_node.and_then(|node| gpus.others.iter().position(|(other, ..)| *other == node));
    let owner_vendor = owner.map(|index| gpus.others[index].1);
    let path = path(
        owner_vendor,
        owner_node == Some(gpus.target_node),
        gpus.target_vendor,
        linear_plane(&dmabuf),
    );
    let Some(format) = copy_format(dmabuf.format().code, path).filter(|_| path != Path::Direct)
    else {
        return;
    };
    let started = Instant::now();
    let size: Size<i32, BufferCoord> = (dmabuf.width() as i32, dmabuf.height() as i32).into();
    let copies = states
        .data_map
        .get_or_insert_threadsafe(SurfaceCopies::default);
    let mut copies = copies.0.lock().unwrap();
    let result = (|| {
        let target_node = gpus.target_node;
        if !copies
            .get(&target_node)
            .is_some_and(|copy| copy.fits(owner_node, path, size, format))
        {
            let copy = GpuCopy::new(gpus.target, owner_node, path, size, format)?;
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
        let owner = owner.map(|index| &mut *gpus.others[index].2);
        copy.update(owner, gpus.target, &dmabuf, &damage)?;
        copy.commit = Some(commit);
        Ok::<_, GlesError>(copy.texture.clone())
    })();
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
            copies.remove(&gpus.target_node);
            prepared.failures += 1;
            tracing::warn!(?path, ?owner_node, target = ?gpus.target_node, ?error, "copying a client buffer for another GPU failed");
        }
    }
    prepared.spent += started.elapsed();
}

/// For the probes: `client` copied for `target` the way a surface's buffer is.
#[cfg(test)]
pub(crate) fn copy_for_probe(
    owner: Option<&mut GlesRenderer>,
    target: &mut GlesRenderer,
    path: Path,
    client: &Dmabuf,
    damage: Option<&[Rectangle<i32, BufferCoord>]>,
    previous: Option<GpuCopy>,
) -> Result<GpuCopy, GlesError> {
    let size: Size<i32, BufferCoord> = (client.width() as i32, client.height() as i32).into();
    let mut copy = match previous {
        Some(copy) => copy,
        None => GpuCopy::new(
            target,
            None,
            path,
            size,
            copy_format(client.format().code, path).ok_or(GlesError::UnsupportedPixelLayout)?,
        )?,
    };
    let full = [whole(size)];
    copy.update(owner, target, client, damage.unwrap_or(&full))?;
    Ok(copy)
}

#[cfg(test)]
impl GpuCopy {
    pub(crate) fn texture(&self) -> &GlesTexture {
        &self.texture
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
    fn intel_linear_at_a_pitch_nvidia_rounds_down_is_copied_by_intel() {
        // 193 and 540 pixels wide: Mesa's tight pitch.
        assert_eq!(
            path(INTEL, false, Vendor::Nvidia, plane(772)),
            Path::Readback
        );
        assert_eq!(
            path(INTEL, false, Vendor::Nvidia, plane(2160)),
            Path::Readback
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
            Path::Readback
        );
    }

    #[test]
    fn intel_tiled_is_copied_by_intel_for_nvidia() {
        assert_eq!(path(INTEL, false, Vendor::Nvidia, None), Path::Readback);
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
