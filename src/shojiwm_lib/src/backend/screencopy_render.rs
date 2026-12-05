//! Render path for wlr-screencopy frames.
//!
//! Given the elements that were just built for an output's normal render, this
//! produces a copy of the output (or a sub-region of it) into a client-provided
//! SHM or DMA-BUF buffer.

use std::ptr;

use smithay::backend::allocator::Fourcc;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::egl::fence::EGLFence;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::RenderElement;
use smithay::backend::renderer::element::utils::{Relocate, RelocateRenderElement};
use smithay::backend::renderer::gles::{GlesMapping, GlesRenderer, GlesTexture};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{Bind, Color32F, ContextId, ExportMem, Offscreen, Renderer};
use smithay::output::Output;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::utils::{Physical, Rectangle, Scale, Size, Transform};
use smithay::wayland::shm;

use crate::protocols::screencopy::{
    Screencopy, ScreencopyBuffer, ScreencopyManagerState, screencopy_shm_buffer_range,
};
use crate::state::ShojiWM;

/// Render and submit all queued screencopies that target `output`.
///
/// For with-damage screencopies, the per-queue damage tracker is consulted and
/// only submits when there's something new. Without-damage screencopies are
/// always rendered and submitted.
/// Render queued screencopies for `output`.
///
/// `content_elements` is the output's normal render minus the cursor;
/// `cursor_elements` is the cursor stack. `present_at` is the vblank this
/// frame was rendered for. The cursor is composited on top of
/// content only when the client requested `overlay_cursor=1`. That gives us
/// HIDDEN vs EMBEDDED cursor modes for output captures, since our compositor's
/// normal render path always includes the cursor.
pub fn process_screencopy_queue_for_output<E: RenderElement<GlesRenderer>>(
    screencopy_state: &mut ScreencopyManagerState,
    loop_handle: &LoopHandle<'static, ShojiWM>,
    renderer: &mut GlesRenderer,
    output: &Output,
    content_elements: &[E],
    cursor_elements: &[E],
    present_at: Option<std::time::Duration>,
) {
    timescope::scope!("screencopy queue output");
    finish_read_backs_in(renderer);
    let profile = crate::env_flag!("SHOJI_SCREENCOPY_PROFILE");
    let entry_at = std::time::Instant::now();
    let mut processed = 0usize;
    let mut waited = 0usize;
    let output_name = output.name();

    screencopy_state.with_queues_mut(|queue| {
        loop {
            // A client that keeps several copies queued gets one frame per
            // render, each `ready` held back to the vblank that frame is shown
            // on: frames arrive at a steady display cadence with the content
            // shown at that moment. A client with a single copy in flight gets
            // `ready` right away instead — holding it back would make its next
            // request miss the render-ahead frame and halve its frame rate.
            let pipelined = queue.is_pipelined();
            if pipelined && present_at.is_some() && queue.last_served_target == present_at {
                if ShojiWM::motion_trace_enabled() {
                    tracing::info!(
                        output = %output_name,
                        present_at_ms = present_at.map(|t| t.as_secs_f64() * 1000.0),
                        "motion trace: screencopy skipped, vblank already served"
                    );
                }
                return;
            }
            let queue_output = queue.last_output.clone();
            let (damage_tracker, front) = queue.split();
            let Some(front) = front else {
                if pipelined
                    && processed == 0
                    && queue_output.as_ref() == Some(output)
                    && ShojiWM::motion_trace_enabled()
                {
                    tracing::info!(
                        output = %output_name,
                        present_at_ms = present_at.map(|t| t.as_secs_f64() * 1000.0),
                        "motion trace: screencopy starved, no copy queued"
                    );
                }
                return;
            };
            if front.output() != output {
                return;
            }
            let with_damage = front.with_damage();

            let buffer_kind = match front.buffer() {
                ScreencopyBuffer::Dmabuf(_) => "dmabuf",
                ScreencopyBuffer::Shm(_) => "shm",
            };
            let buffer_size = front.buffer_size();
            let render_started_at = std::time::Instant::now();
            // Compose a per-frame element list by reference (render elements
            // aren't Clone-able as a whole). Cursor is included only when the
            // client requested overlay_cursor (= EMBEDDED in portal terms).
            let composed_refs: Vec<&E> = if front.overlay_cursor() {
                cursor_elements
                    .iter()
                    .chain(content_elements.iter())
                    .collect()
            } else {
                content_elements.iter().collect()
            };
            let render_result = {
                timescope::scope!("screencopy render frame");
                render_for_screencopy(renderer, output, &composed_refs, damage_tracker, front)
            };
            let render_elapsed = render_started_at.elapsed();

            match render_result {
                Ok((rendered, damages)) => match damages {
                    Some(damages) => {
                        if with_damage {
                            let transform = output.current_transform();
                            let physical_size = transform.transform_size(front.buffer_size());
                            let damages = damages
                                .iter()
                                .map(|dmg| {
                                    dmg.to_logical(1).to_buffer(
                                        1,
                                        transform.invert(),
                                        &physical_size.to_logical(1),
                                    )
                                })
                                .collect::<Vec<_>>();
                            front.damage(damages.into_iter());
                        }
                        let has_sync = matches!(rendered, Some(Rendered::Dmabuf(_)));
                        let screencopy = queue.pop();
                        let ready_at = if pipelined { present_at } else { None };
                        match rendered {
                            Some(Rendered::Shm(buffer, mapping)) => {
                                let handle = loop_handle.clone();
                                read_back_later(renderer, loop_handle, mapping, move |bytes| {
                                    // Dropping the copy unsent tells the client it failed.
                                    match write_shm(&buffer, buffer_size, bytes) {
                                        Ok(()) => screencopy
                                            .submit_after_sync(false, None, ready_at, &handle),
                                        Err(err) => {
                                            tracing::warn!("screencopy read back failed: {err}")
                                        }
                                    }
                                });
                            }
                            Some(Rendered::Dmabuf(sync)) => screencopy.submit_after_sync(
                                false,
                                Some(sync),
                                ready_at,
                                loop_handle,
                            ),
                            None => {
                                screencopy.submit_after_sync(false, None, ready_at, loop_handle)
                            }
                        }
                        if ShojiWM::motion_trace_enabled() {
                            let now = std::time::Duration::from(
                                smithay::utils::Clock::<smithay::utils::Monotonic>::new().now(),
                            );
                            tracing::info!(
                                output = %output_name,
                                present_at_ms = present_at.map(|t| t.as_secs_f64() * 1000.0),
                                lead_ms = present_at
                                    .map(|t| (t.as_secs_f64() - now.as_secs_f64()) * 1000.0),
                                last_served_ms = queue
                                    .last_served_target
                                    .map(|t| t.as_secs_f64() * 1000.0),
                                pipelined,
                                "motion trace: screencopy served"
                            );
                        }
                        queue.last_served_target = present_at;
                        queue.last_output = Some(output.clone());
                        processed += 1;
                        if profile {
                            tracing::info!(
                                output = %output_name,
                                buffer_kind,
                                render_ms = render_elapsed.as_secs_f64() * 1000.0,
                                has_sync,
                                with_damage,
                                "screencopy: submitted frame"
                            );
                        }
                        if pipelined {
                            return;
                        }
                    }
                    None => {
                        waited += 1;
                        if profile {
                            tracing::info!(
                                output = %output_name,
                                buffer_kind,
                                render_ms = render_elapsed.as_secs_f64() * 1000.0,
                                "screencopy: no damage, deferring"
                            );
                        }
                        return;
                    }
                },
                Err(err) => {
                    tracing::warn!("error rendering for screencopy: {err:?}");
                    *damage_tracker = OutputDamageTracker::new((0, 0), 1.0, Transform::Normal);
                    let _ = queue.pop();
                }
            }
        }
    });

    if profile && (processed > 0 || waited > 0) {
        tracing::info!(
            output = %output_name,
            processed,
            waited,
            total_ms = entry_at.elapsed().as_secs_f64() * 1000.0,
            "screencopy: queue drain done"
        );
    }
}

/// What a screencopy render pass left to finish: a DMA-BUF the GPU is still drawing into, or
/// an SHM buffer whose pixels are still being read back.
enum Rendered {
    Dmabuf(SyncPoint),
    Shm(WlBuffer, GlesMapping),
}

/// `(what is left to finish, damage regions)` produced by a screencopy render pass.
type ScreencopyRenderResult =
    Result<(Option<Rendered>, Option<Vec<Rectangle<i32, Physical>>>), Box<dyn std::error::Error>>;

fn render_for_screencopy<E: RenderElement<GlesRenderer>>(
    renderer: &mut GlesRenderer,
    output: &Output,
    elements: &[&E],
    damage_tracker: &mut OutputDamageTracker,
    screencopy: &Screencopy,
) -> ScreencopyRenderResult {
    use smithay::output::OutputModeSource;

    let OutputModeSource::Static {
        size: last_size,
        scale: last_scale,
        transform: last_transform,
    } = damage_tracker.mode().clone()
    else {
        return Err("damage tracker must have static mode".into());
    };

    let size = screencopy.buffer_size();
    let scale: Scale<f64> = output.current_scale().fractional_scale().into();
    let transform = output.current_transform();

    if size != last_size || scale != last_scale || transform != last_transform {
        *damage_tracker = OutputDamageTracker::new(size, scale, transform);
    }

    let region_loc = screencopy.region_loc();
    let relocated_elements = elements
        .iter()
        .map(|element| {
            // `element` is `&&E`; deref once so the wrapped type stays `&E`.
            RelocateRenderElement::from_element(
                *element,
                region_loc.upscale(-1),
                Relocate::Relative,
            )
        })
        .collect::<Vec<_>>();

    let (damages, _) = damage_tracker
        .damage_output(1, &relocated_elements)
        .map_err(|e| format!("damage_output error: {e:?}"))?;
    let damages = damages.cloned();
    if screencopy.with_damage() && damages.is_none() {
        return Ok((None, None));
    }

    let rendered = match screencopy.buffer() {
        ScreencopyBuffer::Dmabuf(dmabuf) => Rendered::Dmabuf(render_to_dmabuf(
            renderer,
            dmabuf.clone(),
            size,
            scale,
            transform,
            &relocated_elements,
        )?),
        ScreencopyBuffer::Shm(wl_buffer) => Rendered::Shm(
            wl_buffer.clone(),
            render_to_shm(
                renderer,
                wl_buffer,
                size,
                scale,
                transform,
                &relocated_elements,
            )?,
        ),
    };

    Ok((Some(rendered), damages))
}

fn render_to_dmabuf(
    renderer: &mut GlesRenderer,
    mut dmabuf: Dmabuf,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
    elements: &[impl RenderElement<GlesRenderer>],
) -> Result<SyncPoint, Box<dyn std::error::Error>> {
    timescope::scope!("screencopy render_to_dmabuf");
    let profile = crate::env_flag!("SHOJI_SCREENCOPY_PROFILE");
    let bind_at = std::time::Instant::now();
    let mut target = renderer.bind(&mut dmabuf)?;
    let bind_ms = bind_at.elapsed().as_secs_f64() * 1000.0;
    let render_at = std::time::Instant::now();
    let mut damage_tracker = OutputDamageTracker::new(size, scale, transform);
    let sync = {
        timescope::scope!("screencopy dmabuf render_output");
        damage_tracker
            .render_output(
                renderer,
                &mut target,
                0,
                elements,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
            )?
            .sync
    };
    let render_ms = render_at.elapsed().as_secs_f64() * 1000.0;
    if profile {
        tracing::info!(bind_ms, render_ms, "screencopy: dmabuf bind+render");
    }
    Ok(sync)
}

fn render_to_shm(
    renderer: &mut GlesRenderer,
    buffer: &WlBuffer,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
    elements: &[impl RenderElement<GlesRenderer>],
) -> Result<GlesMapping, Box<dyn std::error::Error>> {
    timescope::scope!("screencopy render_to_shm");
    let fits = shm::with_buffer_contents(buffer, |_, pool_len, buffer_data| {
        screencopy_shm_buffer_range(pool_len, buffer_data, size).is_some()
    })?;
    if !fits {
        return Err("invalid shm buffer format/size".into());
    }
    render_and_download(renderer, size, scale, transform, Fourcc::Xrgb8888, elements)
}

fn write_shm(
    buffer: &WlBuffer,
    size: Size<i32, Physical>,
    frame: Option<&[u8]>,
) -> Result<(), Box<dyn std::error::Error>> {
    let frame = frame.ok_or("the read back could not be mapped")?;
    shm::with_buffer_contents_mut(buffer, |pool, pool_len, buffer_data| {
        let buffer_range = screencopy_shm_buffer_range(pool_len, buffer_data, size)
            .ok_or("invalid shm buffer format/size")?;
        unsafe { copy_frame_to_shm(pool, pool_len, buffer_range, frame) }
    })?
}

/// A capture's pixels on their way back from the GPU. Mapping them straight after the draw
/// blocked the compositor until the GPU caught up, which on NVIDIA held every output still
/// for up to a second at a time while a screen share or window thumbnails ran.
struct ReadBack {
    context: ContextId<GlesTexture>,
    mapping: GlesMapping,
    written: SyncPoint,
    deliver: Box<dyn FnOnce(Option<&[u8]>)>,
}

thread_local! {
    static READ_BACKS: std::cell::RefCell<Vec<ReadBack>> = std::cell::RefCell::default();
}

/// Hands `mapping`'s pixels to `deliver` from the event loop once the GPU has written them,
/// `None` when they cannot be mapped.
pub(crate) fn read_back_later(
    renderer: &mut GlesRenderer,
    loop_handle: &LoopHandle<'static, ShojiWM>,
    mapping: GlesMapping,
    deliver: impl FnOnce(Option<&[u8]>) + 'static,
) {
    let fd = queue_read_back(renderer, mapping, deliver);
    let watched = fd.is_some_and(|fd| {
        loop_handle
            .insert_source(
                Generic::new(fd, Interest::READ, Mode::OneShot),
                |_, _, state| {
                    finish_read_backs(state);
                    Ok(PostAction::Remove)
                },
            )
            .is_ok()
    });
    if !watched {
        let _ = loop_handle.insert_source(Timer::immediate(), |_, _, state| {
            finish_read_backs(state);
            if READ_BACKS.with(|read_backs| read_backs.borrow().is_empty()) {
                TimeoutAction::Drop
            } else {
                TimeoutAction::ToDuration(std::time::Duration::from_millis(1))
            }
        });
    }
}

/// Queues the read back behind a fence and returns the fence's fd, readable once the GPU is
/// done, when the driver can export one.
fn queue_read_back(
    renderer: &mut GlesRenderer,
    mapping: GlesMapping,
    deliver: impl FnOnce(Option<&[u8]>) + 'static,
) -> Option<std::os::fd::OwnedFd> {
    let display = renderer.egl_context().display().clone();
    let written = renderer
        .with_context(|gl| {
            let fence = EGLFence::create(&display).ok();
            // The fence's fd only signals once the commands before it are submitted.
            unsafe { gl.Flush() };
            fence
        })
        .ok()
        .flatten()
        .map(SyncPoint::from)
        .unwrap_or_else(SyncPoint::signaled);
    let fd = written.export();
    READ_BACKS.with(|read_backs| {
        read_backs.borrow_mut().push(ReadBack {
            context: renderer.context_id(),
            mapping,
            written,
            deliver: Box::new(deliver),
        })
    });
    fd
}

/// Delivers every read back the GPU has finished, on the renderers of the tty's GPUs. A read
/// back from a renderer that is gone is delivered as failed.
fn finish_read_backs(state: &mut ShojiWM) {
    if state.tty_backends.is_empty() {
        return;
    }
    for backend in state.tty_backends.values_mut() {
        finish_read_backs_in(&mut backend.renderer);
    }
    let live: Vec<_> = state
        .tty_backends
        .values()
        .map(|backend| backend.renderer.context_id())
        .collect();
    let orphaned = READ_BACKS.with(|read_backs| {
        let mut read_backs = read_backs.borrow_mut();
        let (orphaned, kept) = std::mem::take(&mut *read_backs)
            .into_iter()
            .partition::<Vec<_>, _>(|read_back| !live.contains(&read_back.context));
        *read_backs = kept;
        orphaned
    });
    for read_back in orphaned {
        (read_back.deliver)(None);
    }
}

/// Delivers the read backs `renderer` started that the GPU has finished.
pub(crate) fn finish_read_backs_in(renderer: &mut GlesRenderer) {
    let context = renderer.context_id();
    let finished = READ_BACKS.with(|read_backs| {
        let mut read_backs = read_backs.borrow_mut();
        let (finished, waiting) = std::mem::take(&mut *read_backs)
            .into_iter()
            .partition::<Vec<_>, _>(|read_back| {
                read_back.context == context && read_back.written.is_reached()
            });
        *read_backs = waiting;
        finished
    });
    for read_back in finished {
        let pixels = renderer.map_texture(&read_back.mapping).ok();
        (read_back.deliver)(pixels);
    }
}

unsafe fn copy_frame_to_shm(
    pool: *mut u8,
    pool_len: usize,
    buffer_range: std::ops::Range<usize>,
    frame: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    if buffer_range.start > buffer_range.end || buffer_range.end > pool_len {
        return Err("shm buffer lies outside its pool".into());
    }
    let buffer_len = buffer_range.end - buffer_range.start;
    if frame.len() < buffer_len {
        return Err("downloaded frame is smaller than the buffer".into());
    }
    unsafe {
        ptr::copy_nonoverlapping(frame.as_ptr(), pool.add(buffer_range.start), buffer_len);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_back_delivers_what_was_drawn_once_the_gpu_is_done() {
        use smithay::backend::egl::{EGLContext, EGLDisplay};
        use smithay::backend::renderer::{Frame, Renderer};
        let mut tested = 0;
        for node in ["/dev/dri/renderD128", "/dev/dri/renderD129"] {
            let Some(mut renderer) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(node)
                .ok()
                .and_then(|fd| smithay::backend::allocator::gbm::GbmDevice::new(fd).ok())
                .and_then(|gbm| unsafe { EGLDisplay::new(gbm).ok() })
                .and_then(|egl| EGLContext::new(&egl).ok())
                .and_then(|ctx| unsafe { GlesRenderer::new(ctx).ok() })
            else {
                continue;
            };
            let size = Size::<i32, smithay::utils::Buffer>::from((64, 32));
            let mut texture = capture_texture(&mut renderer, Fourcc::Xrgb8888, size).unwrap();
            let mapping = {
                let mut target = renderer.bind(&mut texture).unwrap();
                let physical = Size::<i32, Physical>::from((64, 32));
                let mut frame = renderer
                    .render(&mut target, physical, Transform::Normal)
                    .unwrap();
                frame
                    .clear(
                        Color32F::new(1.0, 0.0, 0.0, 1.0),
                        &[Rectangle::from_size(physical)],
                    )
                    .unwrap();
                let _ = frame.finish().unwrap();
                drop(target);
                let target = renderer.bind(&mut texture).unwrap();
                renderer
                    .copy_framebuffer(&target, Rectangle::from_size(size), Fourcc::Xrgb8888)
                    .unwrap()
            };
            let got = std::rc::Rc::new(std::cell::RefCell::new(None::<Option<Vec<u8>>>));
            let sink = got.clone();
            let fd = queue_read_back(&mut renderer, mapping, move |pixels| {
                *sink.borrow_mut() = Some(pixels.map(<[u8]>::to_vec));
            });
            assert!(
                got.borrow().is_none(),
                "{node}: delivered before the event loop ran"
            );
            eprintln!("{node}: fence fd exported: {}", fd.is_some());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while got.borrow().is_none() && std::time::Instant::now() < deadline {
                finish_read_backs_in(&mut renderer);
            }
            let pixels = got
                .borrow_mut()
                .take()
                .flatten()
                .expect("read back delivered");
            assert_eq!(pixels.len(), 64 * 32 * 4, "{node}");
            assert!(
                pixels.chunks(4).all(|px| px[..3] == [0, 0, 255]),
                "{node}: not the red that was drawn: {:?}",
                &pixels[..8]
            );
            tested += 1;
        }
        if tested == 0 {
            eprintln!("no GPU render node; skipped");
        }
    }

    #[test]
    fn shm_copy_leaves_bytes_outside_buffer_untouched() {
        let mut pool = vec![0xA5; 10];
        let frame = [1, 2, 3, 4];

        unsafe {
            copy_frame_to_shm(pool.as_mut_ptr(), pool.len(), 3..7, &frame).unwrap();
        }

        assert_eq!(pool, [0xA5, 0xA5, 0xA5, 1, 2, 3, 4, 0xA5, 0xA5, 0xA5]);
    }

    #[test]
    fn shm_copy_rejects_a_short_frame_without_writing() {
        let mut pool = vec![0xA5; 10];

        let result = unsafe { copy_frame_to_shm(pool.as_mut_ptr(), pool.len(), 3..7, &[1, 2, 3]) };

        assert!(result.is_err());
        assert_eq!(pool, [0xA5; 10]);
    }

    #[test]
    fn shm_copy_rejects_invalid_ranges_without_writing() {
        let mut pool = vec![0xA5; 10];
        let frame = [1, 2, 3, 4];
        let reversed_range = std::ops::Range { start: 7, end: 3 };

        for range in [8..12, reversed_range] {
            let result = unsafe { copy_frame_to_shm(pool.as_mut_ptr(), pool.len(), range, &frame) };
            assert!(result.is_err());
        }
        assert_eq!(pool, [0xA5; 10]);
    }
}

/// Draws `elements` into this renderer's kept texture for the capture's size and format and
/// starts reading it back: a texture made per captured frame and freed after stalled the
/// compositor on NVIDIA, whose driver spins in glDeleteTextures until the GPU lets go of it.
pub(crate) fn render_and_download(
    renderer: &mut GlesRenderer,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    transform: Transform,
    fourcc: Fourcc,
    elements: &[impl RenderElement<GlesRenderer>],
) -> Result<smithay::backend::renderer::gles::GlesMapping, Box<dyn std::error::Error>> {
    timescope::scope!("screencopy render_and_download");
    let buffer_size = size.to_logical(1).to_buffer(1, Transform::Normal);
    let mut texture = capture_texture(renderer, fourcc, buffer_size)?;
    {
        let mut target = renderer.bind(&mut texture)?;
        let mut damage_tracker = OutputDamageTracker::new(size, scale, transform);
        let _ = {
            timescope::scope!("screencopy shm render_output");
            damage_tracker.render_output(
                renderer,
                &mut target,
                0,
                elements,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
            )?
        };
    }
    let target = renderer.bind(&mut texture)?;
    let mapping = {
        timescope::scope!("screencopy shm copy_framebuffer");
        renderer.copy_framebuffer(&target, Rectangle::from_size(buffer_size), fourcc)?
    };
    Ok(mapping)
}

type CaptureTextureKey = (
    smithay::backend::renderer::ContextId<GlesTexture>,
    Fourcc,
    (i32, i32),
);

thread_local! {
    /// One texture per renderer and capture size and format, with when it was last used. The
    /// read back is copied out of it before the next capture draws, in the same GL context.
    static CAPTURE_TEXTURES: std::cell::RefCell<
        std::collections::HashMap<CaptureTextureKey, (GlesTexture, std::time::Instant)>,
    > = std::cell::RefCell::default();
}

/// Captures of a size or format nothing asked for in this long give their texture back.
const CAPTURE_TEXTURE_IDLE: std::time::Duration = std::time::Duration::from_secs(5);

fn capture_texture(
    renderer: &mut GlesRenderer,
    fourcc: Fourcc,
    size: Size<i32, smithay::utils::Buffer>,
) -> Result<GlesTexture, smithay::backend::renderer::gles::GlesError> {
    let key = (
        smithay::backend::renderer::Renderer::context_id(renderer),
        fourcc,
        (size.w, size.h),
    );
    let now = std::time::Instant::now();
    let kept = CAPTURE_TEXTURES.with(|textures| {
        let mut textures = textures.borrow_mut();
        textures
            .retain(|k, (_, used)| *k == key || now.duration_since(*used) < CAPTURE_TEXTURE_IDLE);
        textures.get_mut(&key).map(|(texture, used)| {
            *used = now;
            texture.clone()
        })
    });
    if let Some(texture) = kept {
        return Ok(texture);
    }
    let texture: GlesTexture = renderer.create_buffer(fourcc, size)?;
    CAPTURE_TEXTURES.with(|textures| textures.borrow_mut().insert(key, (texture.clone(), now)));
    Ok(texture)
}
