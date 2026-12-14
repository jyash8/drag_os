//! `zwlr_screencopy_manager_v1` protocol + compositor offscreen PNG screenshot
//! capture shared across both the `winit` and `kms` render loops.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::OutputDamageTracker,
            element::RenderElement,
            gles::{GlesRenderer, GlesTexture},
            Bind, Color32F, ExportMem, Offscreen,
        },
    },
    output::Output,
    reexports::{
        wayland_protocols_wlr::screencopy::v1::server::{
            zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
            zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
        },
        wayland_server::{
            backend::GlobalId,
            protocol::{wl_buffer::WlBuffer, wl_shm},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
    utils::{Buffer as BufferCoord, Logical, Physical, Rectangle, Scale, Size, Transform},
    wayland::shm::with_buffer_contents_mut,
};

#[derive(Debug)]
pub struct PendingScreencopy {
    pub frame: ZwlrScreencopyFrameV1,
    pub buffer: WlBuffer,
    pub region: Rectangle<i32, Physical>,
    pub overlay_cursor: bool,
    pub with_damage: bool,
}

#[derive(Debug, Clone)]
pub struct ScreencopyFrameData {
    inner: Arc<Mutex<ScreencopyFrameInner>>,
}

#[derive(Debug)]
struct ScreencopyFrameInner {
    region: Rectangle<i32, Physical>,
    overlay_cursor: bool,
    used: bool,
}

pub trait ScreencopyHandler: Sized + 'static {
    fn queue_screencopy(&mut self, job: PendingScreencopy);
    fn output_physical_geometry(&self, output: &Output) -> Option<(Size<i32, Physical>, f64)>;
}

#[derive(Debug)]
pub struct ScreencopyManagerState {
    #[allow(dead_code)]
    global: GlobalId,
}

impl ScreencopyManagerState {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrScreencopyManagerV1, ()>,
        D: Dispatch<ZwlrScreencopyManagerV1, ()>,
        D: Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameData>,
        D: ScreencopyHandler + 'static,
    {
        let global = dh.create_global::<D, ZwlrScreencopyManagerV1, _>(3, ());
        Self { global }
    }
}

impl<D> GlobalDispatch<ZwlrScreencopyManagerV1, (), D> for ScreencopyManagerState
where
    D: ScreencopyHandler
        + GlobalDispatch<ZwlrScreencopyManagerV1, ()>
        + Dispatch<ZwlrScreencopyManagerV1, ()>
        + Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameData>,
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }
}

impl<D> Dispatch<ZwlrScreencopyManagerV1, (), D> for ScreencopyManagerState
where
    D: ScreencopyHandler + Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameData>,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        let (frame, overlay_cursor, output, req_region) = match request {
            zwlr_screencopy_manager_v1::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => (frame, overlay_cursor != 0, output, None),
            zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => (
                frame,
                overlay_cursor != 0,
                output,
                Some(Rectangle::<i32, Logical>::new(
                    (x, y).into(),
                    (width.max(0), height.max(0)).into(),
                )),
            ),
            zwlr_screencopy_manager_v1::Request::Destroy => return,
            _ => return,
        };

        let Some(out) = Output::from_resource(&output) else {
            let f = data_init.init(
                frame,
                ScreencopyFrameData {
                    inner: Arc::new(Mutex::new(ScreencopyFrameInner {
                        region: Rectangle::default(),
                        overlay_cursor: false,
                        used: true,
                    })),
                },
            );
            f.failed();
            return;
        };

        let Some((phys_size, scale)) = state.output_physical_geometry(&out) else {
            let f = data_init.init(
                frame,
                ScreencopyFrameData {
                    inner: Arc::new(Mutex::new(ScreencopyFrameInner {
                        region: Rectangle::default(),
                        overlay_cursor: false,
                        used: true,
                    })),
                },
            );
            f.failed();
            return;
        };

        let region = match req_region {
            Some(logical_r) => {
                let phys_r = logical_r.to_physical_precise_round(scale);
                let out_rect = Rectangle::<i32, Physical>::new((0, 0).into(), phys_size);
                phys_r.intersection(out_rect).unwrap_or_default()
            }
            None => Rectangle::new((0, 0).into(), phys_size),
        };

        let frame_data = ScreencopyFrameData {
            inner: Arc::new(Mutex::new(ScreencopyFrameInner {
                region,
                overlay_cursor,
                used: false,
            })),
        };
        let frame_obj = data_init.init(frame, frame_data);

        if region.size.w <= 0 || region.size.h <= 0 {
            frame_obj.failed();
            return;
        }

        let w = region.size.w as u32;
        let h = region.size.h as u32;
        let stride = w * 4;
        frame_obj.buffer(wl_shm::Format::Argb8888, w, h, stride);
        if frame_obj.version() >= 3 {
            frame_obj.buffer_done();
        }
    }
}

impl<D> Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameData, D> for ScreencopyManagerState
where
    D: ScreencopyHandler,
{
    fn request(
        state: &mut D,
        _client: &Client,
        frame: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        data: &ScreencopyFrameData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let (buffer, with_damage) = match request {
            zwlr_screencopy_frame_v1::Request::Copy { buffer } => (buffer, false),
            zwlr_screencopy_frame_v1::Request::CopyWithDamage { buffer } => (buffer, true),
            zwlr_screencopy_frame_v1::Request::Destroy => return,
            _ => return,
        };

        let mut inner = data.inner.lock().unwrap();
        if inner.used {
            frame.post_error(
                zwlr_screencopy_frame_v1::Error::AlreadyUsed,
                "frame already used",
            );
            return;
        }
        inner.used = true;
        let region = inner.region;
        let overlay_cursor = inner.overlay_cursor;
        drop(inner);

        state.queue_screencopy(PendingScreencopy {
            frame: frame.clone(),
            buffer,
            region,
            overlay_cursor,
            with_damage,
        });
    }
}

#[macro_export]
macro_rules! delegate_screencopy {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1: ()
        ] => $crate::screencopy::ScreencopyManagerState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1: ()
        ] => $crate::screencopy::ScreencopyManagerState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1: $crate::screencopy::ScreencopyFrameData
        ] => $crate::screencopy::ScreencopyManagerState);
    };
}

/// Render `elements` into an offscreen `GlesTexture` and copy `region` out as
/// tightly packed top-to-bottom RGBA8 pixels (`Abgr8888` byte order on LE).
fn render_offscreen_rgba<E: RenderElement<GlesRenderer>>(
    renderer: &mut GlesRenderer,
    output_size: Size<i32, Physical>,
    scale: f64,
    elements: &[E],
    clear_color: [f32; 4],
    region: Rectangle<i32, Physical>,
) -> anyhow::Result<Vec<u8>> {
    let buf_size: Size<i32, BufferCoord> = (output_size.w, output_size.h).into();
    let mut tex: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, buf_size)?;
    {
        let mut target = renderer.bind(&mut tex)?;
        let mut tracker = OutputDamageTracker::new(
            output_size,
            Scale::from(scale),
            Transform::Normal,
        );
        tracker.render_output(
            renderer,
            &mut target,
            0,
            elements,
            Color32F::new(clear_color[0], clear_color[1], clear_color[2], clear_color[3]),
        ).map_err(|e| anyhow::anyhow!("render_output failed: {e:?}"))?;
    }
    let read_region = Rectangle::<i32, BufferCoord>::new(
        (region.loc.x, region.loc.y).into(),
        (region.size.w, region.size.h).into(),
    );
    let mapping = renderer.copy_texture(&tex, read_region, Fourcc::Abgr8888)?;
    let raw = renderer.map_texture(&mapping)?;
    Ok(raw.to_vec())
}

pub fn process_pending_captures<E: RenderElement<GlesRenderer>>(
    renderer: &mut GlesRenderer,
    output_size: Size<i32, Physical>,
    scale: f64,
    elements: &[E],
    cursor_elem_count: usize,
    clear_color: [f32; 4],
    pending_screencopies: &mut Vec<PendingScreencopy>,
    pending_screenshot: &mut Option<String>,
) -> Option<Result<String, String>> {
    let mut screenshot_result = None;

    if let Some(path) = pending_screenshot.take() {
        let full = Rectangle::new((0, 0).into(), output_size);
        let res = render_offscreen_rgba(renderer, output_size, scale, elements, clear_color, full)
            .and_then(|rgba| {
                image::save_buffer(
                    &path,
                    &rgba,
                    output_size.w as u32,
                    output_size.h as u32,
                    image::ColorType::Rgba8,
                )?;
                Ok(path.clone())
            })
            .map_err(|e| format!("{e}"));
        screenshot_result = Some(res);
    }

    if !pending_screencopies.is_empty() {
        let jobs: Vec<PendingScreencopy> = pending_screencopies.drain(..).collect();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs();
        let tv_sec_hi = (secs >> 32) as u32;
        let tv_sec_lo = (secs & 0xFFFF_FFFF) as u32;
        let tv_nsec = now.subsec_nanos();

        for job in jobs {
            let elem_slice = if job.overlay_cursor || cursor_elem_count >= elements.len() {
                elements
            } else {
                &elements[cursor_elem_count..]
            };
            let copy_res = render_offscreen_rgba(
                renderer,
                output_size,
                scale,
                elem_slice,
                clear_color,
                job.region,
            );
            let Ok(rgba) = copy_res else {
                job.frame.failed();
                continue;
            };

            let w = job.region.size.w;
            let h = job.region.size.h;
            let write_res = with_buffer_contents_mut(&job.buffer, |ptr, len, buf_data| {
                if buf_data.format != wl_shm::Format::Argb8888
                    && buf_data.format != wl_shm::Format::Xrgb8888
                    && buf_data.format != wl_shm::Format::Abgr8888
                    && buf_data.format != wl_shm::Format::Xbgr8888
                {
                    return false;
                }
                if buf_data.width != w || buf_data.height != h {
                    return false;
                }
                let stride = buf_data.stride as usize;
                let offset = buf_data.offset as usize;
                let needed = offset + stride * (h as usize);
                if len < needed {
                    return false;
                }
                let swizzle_rb = matches!(
                    buf_data.format,
                    wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888
                );
                let dst = unsafe { std::slice::from_raw_parts_mut(ptr.add(offset), stride * (h as usize)) };
                for row in 0..(h as usize) {
                    let src_row = &rgba[row * (w as usize) * 4..(row + 1) * (w as usize) * 4];
                    let dst_row = &mut dst[row * stride..row * stride + (w as usize) * 4];
                    if swizzle_rb {
                        for px in 0..(w as usize) {
                            let s = px * 4;
                            dst_row[s] = src_row[s + 2];
                            dst_row[s + 1] = src_row[s + 1];
                            dst_row[s + 2] = src_row[s];
                            dst_row[s + 3] = src_row[s + 3];
                        }
                    } else {
                        dst_row.copy_from_slice(src_row);
                    }
                }
                true
            });

            match write_res {
                Ok(true) => {
                    if job.with_damage {
                        job.frame.damage(0, 0, w as u32, h as u32);
                    }
                    job.frame.flags(zwlr_screencopy_frame_v1::Flags::empty());
                    job.frame.ready(tv_sec_hi, tv_sec_lo, tv_nsec);
                }
                _ => {
                    job.frame.failed();
                }
            }
        }
    }

    screenshot_result
}
