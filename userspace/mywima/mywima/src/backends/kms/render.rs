use std::{
    collections::HashMap,
    os::unix::io::RawFd,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::gbm::{GbmAllocator, GbmDevice},
        drm::{
            compositor::{FrameFlags, PrimaryPlaneElement},
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutput, DrmOutputRenderElements},
        },
        renderer::{
            element::{texture::TextureBuffer, AsRenderElements, RenderElement},
            gles::{GlesRenderer, GlesTexture},
            utils::CommitCounter,
            ImportDma,
        },
    },
    desktop::WindowSurfaceType,
    output::Output,
    reexports::drm::control::crtc,
    utils::{Buffer, IsAlive, Logical, Physical, Point, Scale, Size},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};

pub type KmsDrmOutput = DrmOutput<
    GbmAllocator<smithay::backend::drm::DrmDeviceFd>,
    GbmFramebufferExporter<smithay::backend::drm::DrmDeviceFd>,
    (),
    smithay::backend::drm::DrmDeviceFd,
>;

use crate::{
    data,
    element::{self, MyRenderElement, PointerElement},
    state,
};

use super::damage::{send_frame_damage, DrmClipRect};
use super::input::send_tap_click;

/// `MYWIMA_DAMAGE_LOG=1` prints the primary-plane damage of every rendered
/// frame (rect count and covered pixels). This is the set smithay's damage
/// tracker resolved for the frame, so it directly verifies whether a
/// keystroke-only update still reports the whole output.
fn damage_log_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("MYWIMA_DAMAGE_LOG").is_some())
}

pub struct RenderState {
    pub frame_count: u64,
    pub last_ptr: Point<f64, Logical>,
    pub last_count: usize,
    pub last_status: smithay::input::pointer::CursorImageStatus,
    pub last_second: u64,
    pub title_texts: HashMap<smithay::desktop::Window, crate::element::TitleText>,
    pub last_presented_commit: Option<CommitCounter>,
    pub last_print: Instant,
}

impl RenderState {
    pub fn new(initial_ptr: Point<f64, Logical>) -> Self {
        Self {
            frame_count: 0,
            last_ptr: initial_ptr,
            last_count: 0,
            last_status: smithay::input::pointer::CursorImageStatus::default_named(),
            last_second: 0,
            title_texts: HashMap::new(),
            last_presented_commit: None,
            last_print: Instant::now(),
        }
    }

    pub fn render_frame(
        &mut self,
        data: &mut data::Data,
        drm_outputs: &mut HashMap<crtc::Handle, (Output, KmsDrmOutput, smithay::reexports::drm::control::connector::Handle)>,
        renderer: &mut GlesRenderer,
        pointer_element: &mut PointerElement<GlesTexture>,
        primary_output_size: Size<i32, Physical>,
        primary_crtc_id: u32,
        drm_ioctl_fd: RawFd,
        wallpaper_buffer: Option<&(TextureBuffer<GlesTexture>, Size<i32, Buffer>)>,
        start_time: Instant,
        start_ms: u64,
        last_input_ms: &std::sync::Arc<std::sync::Mutex<u64>>,
        total_input_seen: &std::sync::Arc<std::sync::Mutex<u64>>,
    ) {
                if data.state.workspaces.has_dead_window() {
                    data.state.workspaces.refresh_geometry(&mut data.state.space);
                    data.state.render_requested = true;
                    data.state.clear_title_cache = true;
                }
    
                // Advance the window animations (a window moving or resizing to
                // its new place). While one is running the scene changes every
                // frame, so a frame has to be drawn even if nothing was committed.
                if data
                    .state
                    .workspaces
                    .tick_animations(&mut data.state.space, std::time::Instant::now())
                {
                    data.state.render_requested = true;
                }
    
                // A tap that was not followed by another one becomes a click
                // once the double-tap window has passed.
                if data.state.touch_taps.has_pending() {
                    let pointer = data.state.seat.get_pointer().unwrap();
                    let now = std::time::Instant::now();
                    if let Some(button) = data.state.touch_taps.expire(now) {
                        let time = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u32;
                        send_tap_click(&mut data.state, &pointer, button, time);
                    }
                }
    
                // ponytail: skip GL when the scene is static so input dispatch
                // runs at ~1kHz instead of the render rate; the clock second
                // tick is the only time-based trigger. Client commits set
                // render_requested.
                let ptr = data.state.pointer_location;
                let count = data.state.space.elements().count();
                let committed = std::mem::replace(&mut data.state.render_requested, false);
                let second = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
                let dirty = self.frame_count < 5
                    || committed
                    || !data.state.pending_screencopies.is_empty()
                    || data.state.pending_screenshot.is_some()
                    || ptr != self.last_ptr
                    || data.state.bar.dock_animating()
                    || count != self.last_count
                    || data.state.cursor_status != self.last_status
                    || second != self.last_second;
                // if self.frame_count <= 2 {
                //     eprintln!("[kms-loop] frame={} rendering (session active)", self.frame_count);
                // }
                if dirty {
                    self.last_ptr = ptr;
                    self.last_count = count;
                    self.last_status = data.state.cursor_status.clone();
                    self.last_second = second;
                    // Eagerly drop cached title texts for windows that are gone:
                    if data.state.clear_title_cache {
                        data.state.clear_title_cache = false;
                        self.title_texts.clear();
                    } else {
                        self.title_texts.retain(|w, _| w.alive() && data.state.space.elements().any(|e| *e == *w));
                    }
                for (_crtc, (output, drm_output, _conn)) in drm_outputs.iter_mut() {
                    pointer_element.set_current_delay(&data.state.clock);
                    pointer_element.set_status(data.state.cursor_status.clone());
    
                    let scale = Scale::from(output.current_scale().fractional_scale());
                    let cursor_pos = data.state.pointer_location;
                    let cursor_pos_scaled = cursor_pos.to_physical(scale).to_i32_round();
    
                    let mut elements = Vec::<MyRenderElement>::new();
    
                    // 1. Pointer cursor (topmost)
                    elements.extend(pointer_element.render_elements::<MyRenderElement>(
                        renderer,
                        cursor_pos_scaled,
                        scale,
                        1.0,
                    ));
                    let cursor_elem_count = elements.len();
    
                    let output_mode_size = output.current_mode().map(|m| m.size).unwrap_or(primary_output_size);
                    let output_logical: Size<i32, Logical> = output_mode_size.to_f64().to_logical(scale).to_i32_round();
    
                    if data.state.is_locked {
                        for lock_surface in data.state.lock_surfaces.values() {
                            let lock_elems = smithay::backend::renderer::element::surface::render_elements_from_surface_tree(
                                renderer,
                                lock_surface.wl_surface(),
                                (0, 0),
                                1.0,
                                1.0,
                                smithay::backend::renderer::element::Kind::Unspecified,
                            );
                            for elem in lock_elems {
                                elements.push(MyRenderElement::Surface(elem));
                            }
                        }
                    } else {
                    // ponytail: chrome BEFORE space/wallpaper, text before its
                    // background — smithay takes elements front-to-back: later
                    // elements are occluded by earlier opaque ones, so the bar
                    // (previously pushed last) sat behind the wallpaper.
                    if data.state.config.builtin_bar {
                        elements.extend(crate::bar::render_bar(renderer, &mut data.state, output_logical));
                    }
    
                    // 2b. Window borders from active workspace (skip CSD clients)
                    elements.extend(
                        data.state
                            .workspaces
                            .render_elements(
                                &data.state.space,
                                renderer,
                                &data.state.csd_windows,
                            ),
                    );
    
                    // 3. Server-side window decorations (titlebar + close button) drawn on top of windows
                    for window in data.state.space.elements() {
                        if !window.alive() {
                            continue;
                        }
                        // A fullscreen window has no decoration: drawing a
                        // titlebar would cover its top 30 px.
                        if data.state.workspaces.is_fullscreen() {
                            continue;
                        }
                        if !data.state.workspaces.is_ssd(window) {
                            continue;
                        }
                        if let Some(geom) = data.state.space.element_geometry(window) {
                            // Skip until the client commits a real size (avoid a
                            // bogus-width/position titlebar during slow client
                            // startup such as Tor).
                            if geom.size.w <= 0 || geom.size.h <= 0 {
                                continue;
                            }
                            let title = crate::workspace::window_title_and_app_id(window).0;
                            let w = geom.size.w.max(60);
                            let max_tb_x = (output_logical.w - w).max(0);
                            let max_tb_y = (output_logical.h - 30).max(0);
                            let tb_x = geom.loc.x.clamp(0, max_tb_x);
                            let tb_y = (geom.loc.y - 30).clamp(0, max_tb_y);
                            // Keep titlebar within horizontal screen bounds.
                            let w = w.min((output_logical.w - tb_x).max(1));
                            // The title text and window decoration textures are cached on the GPU
                            // and only re-uploaded when the title string changes or when first created.
                            let entry = self.title_texts
                                .entry(window.clone())
                                .or_insert_with(|| crate::element::TitleText::build(renderer, &title, None));
                            if entry.title != title {
                                *entry = crate::element::TitleText::build(renderer, &title, Some(entry));
                            }
                            for dec in crate::element::create_titlebar_elements(
                                renderer,
                                tb_x,
                                tb_y,
                                w,
                                entry,
                                &data.state.config,
                            ) {
                                elements.push(dec);
                            }
                        }
                    }
    
                    // 3b. Space windows and Layer-shell surfaces (Overlay, Top, Windows, Bottom, Background)
                    let space_res = smithay::desktop::space::space_render_elements(
                        renderer,
                        [&data.state.space],
                        output,
                        1.0,
                    );
                    match space_res {
                        Ok(space_elements) => {
                            for elem in space_elements {
                                match elem {
                                    smithay::desktop::space::SpaceRenderElements::Element(elem) => {
                                        elements.push(MyRenderElement::from(elem));
                                    }
                                    smithay::desktop::space::SpaceRenderElements::Surface(surf) => {
                                        elements.push(MyRenderElement::from(surf));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Err(ref e) => {
                            eprintln!("[kms] space_render_elements error: {:?}", e);
                        }
                    }
    
                    // 4. Background wallpaper (bottom-most: smithay takes elements
                    // front-to-back, so it must be pushed *after* every window).
                    if let Some((buffer, img_size)) = wallpaper_buffer {
                        elements.push(MyRenderElement::from(crate::element::create_wallpaper_element(
                            buffer,
                            *img_size,
                            output_logical,
                        )));
                    }
                    }

                    let clear_color = if data.state.is_locked {
                        [0.0, 0.0, 0.0, 1.0]
                    } else {
                        [0.118, 0.118, 0.180, 1.0]
                    };

                    if !data.state.pending_screencopies.is_empty() || data.state.pending_screenshot.is_some() {
                        if let Some(res) = crate::screencopy::process_pending_captures(
                            renderer,
                            output_mode_size,
                            output.current_scale().fractional_scale(),
                            &elements,
                            cursor_elem_count,
                            clear_color,
                            &mut data.state.pending_screencopies,
                            &mut data.state.pending_screenshot,
                        ) {
                            match res {
                                Ok(path) => {
                                    println!("[screenshot] saved {}", path);
                                    data.state.emit_ipc_event(
                                        "system",
                                        "screenshot.saved",
                                        serde_json::json!({ "path": path }),
                                    );
                                }
                                Err(e) => eprintln!("[screenshot] failed: {e}"),
                            }
                        }
                    }
    
                    // Suppressed [kms-render] frame logs to reduce noise
                    // if self.frame_count <= 3 || self.frame_count % 300 == 0 || space_count > 0 || border_count > 0 {
                    //     println!(
                    //         "[kms-render] frame #{} | borders={} space_elems={} total_elems={}",
                    //         self.frame_count, border_count, space_count, elements.len()
                    //     );
                    // }
    
                    let needs_initial_frame = output
                        .user_data()
                        .get::<std::sync::atomic::AtomicBool>()
                        .map(|b| b.swap(false, std::sync::atomic::Ordering::SeqCst))
                        .unwrap_or(false);
    
                    // Reborrow for the FnMut closure below: Option<CommitCounter>
                    // is Copy, so naming the variable directly would capture it
                    // by value and silently drop commit updates.
                    let last_commit_slot = &mut self.last_presented_commit;
                    drm_output.with_compositor(|compositor| {
                        // Stale-region guard: a swapchain slot reused with a
                        // stale age keeps whatever an older frame left where
                        // the damage set is incomplete (leftover console text
                        // and black boxes at startup and on client map/unmap).
                        // Resetting the ages makes the next frames fully
                        // repainted.
                        {
                            static FRAMES: std::sync::atomic::AtomicU64 =
                                std::sync::atomic::AtomicU64::new(0);
                            static LAST_ELEMS: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(usize::MAX);
                            let n = FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let cur = elements.len();
                            let prev = LAST_ELEMS.swap(cur, std::sync::atomic::Ordering::Relaxed);
                            if n < 3 || cur != prev {
                                compositor.reset_buffer_ages();
                            }
                        }
                        let render_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            compositor.render_frame::<_, MyRenderElement>(
                                renderer,
                                &elements,
                                clear_color,
                                FrameFlags::DEFAULT,
                            )
                        }));
                        match render_result {
                            Ok(Ok(frame_result)) => {
                                // ponytail: present damage for the kernel
                                // damage-clips path. Buffer-age-correct via
                                // damage_since(last presented commit): skipped
                                // frames accumulate automatically; stale windows
                                // and fresh/direct-scanout buffers resolve to
                                // full frame (kernel full-fallback). Send BEFORE
                                // queue so clips are pending when the flip lands.
                                let mut full_frame = true;
                                let mut clips: Vec<DrmClipRect> = Vec::new();
                                let mut cur_commit: Option<CommitCounter> = None;
                                let mut damage_area: u64 = 0;
                                if let PrimaryPlaneElement::Swapchain(elem) =
                                    &frame_result.primary_element
                                {
                                    cur_commit = Some(elem.damage.current_commit());
                                    if let Some(set) = elem.damage.damage_since(*last_commit_slot) {
                                        full_frame = false;
                                        // BufferCoords == pixels at scale 1.0 /
                                        // Normal (fixed for this backend).
                                        let (ow, oh) = (primary_output_size.w, primary_output_size.h);
                                        for r in set {
                                            let x1 = r.loc.x.max(0).min(ow);
                                            let y1 = r.loc.y.max(0).min(oh);
                                            let x2 = r.loc.x.saturating_add(r.size.w).max(0).min(ow);
                                            let y2 = r.loc.y.saturating_add(r.size.h).max(0).min(oh);
                                            if x2 > x1 && y2 > y1 {
                                                // Too fragmented: full is cheaper
                                                // than clips (kernel caps at 12).
                                                if clips.len() >= 12 {
                                                    full_frame = true;
                                                    clips.clear();
                                                    break;
                                                }
                                                damage_area += (x2 - x1) as u64 * (y2 - y1) as u64;
                                                clips.push(DrmClipRect {
                                                    x1: x1 as u16,
                                                    y1: y1 as u16,
                                                    x2: x2 as u16,
                                                    y2: y2 as u16,
                                                });
                                            }
                                        }
                                    }
                                }
                                if damage_log_enabled() {
                                    let output_area = primary_output_size.w as u64
                                        * primary_output_size.h as u64;
                                    println!(
                                        "[kms-damage] rects={} area={}px ({:.1}% of {}) full={}",
                                        clips.len(),
                                        damage_area,
                                        if output_area > 0 {
                                            100.0 * damage_area as f64 / output_area as f64
                                        } else {
                                            0.0
                                        },
                                        output_area,
                                        full_frame
                                    );
                                }
                                // Force full frame: damage clips were not covering the terminal region.
                                let full_frame = true;
                                let will_flip = !frame_result.is_empty || needs_initial_frame;
                                if will_flip && (!clips.is_empty() || full_frame) {
                                    send_frame_damage(drm_ioctl_fd, primary_crtc_id, full_frame, &clips);
                                }
                                if !frame_result.is_empty || needs_initial_frame {
                                    // Always present.
                                    //
                                    // This used to be gated on `!frame_result.needs_sync()`,
                                    // skipping the frame when the renderer reported
                                    // pending GPU work. On the DragOS virtio-gpu driver
                                    // needs_sync() is a permanent false positive: our
                                    // VIRTGPU_EXECBUF path is fully synchronous
                                    // (submit_3d busy-waits for the host to consume the
                                    // command) and raises the out-fence before the ioctl
                                    // returns, so there is never genuinely pending work.
                                    //
                                    // Skipping therefore meant queue_frame() was never
                                    // called, so no DRM_IOCTL_MODE_PAGE_FLIP was ever
                                    // issued, so the host's scanout was never pointed at
                                    // anything -- a black screen with no error anywhere.
                                    // Rendering happened; presentation never did.
                                    match compositor.queue_frame(()) {
                                        Ok(()) => {
                                            // Damage now presented; future
                                            // damage_since() covers from here.
                                            if let Some(c) = cur_commit {
                                                *last_commit_slot = Some(c);
                                            }
                                        }
                                        Err(e) => {
                                            eprintln!("[kms] queue_frame error: {:?}", e);
                                        }
                                    }
                                    // (debug removed)
                                }
                            }
                            Ok(Err(e)) => {
                                eprintln!("[kms] render_frame error: {:?}", e);
                            }
                            Err(panic_payload) => {
                                eprintln!(
                                    "[kms] render_frame PANIC caught — skipping frame. Payload: {:?}",
                                    panic_payload
                                );
                                if let Some(s) = panic_payload.downcast_ref::<&str>() {
                                    eprintln!("[kms] panic message: {}", s);
                                }
                                if let Some(s) = panic_payload.downcast_ref::<String>() {
                                    eprintln!("[kms] panic message: {}", s);
                                }
                            }
                        }
                    });
                } // end for outputs
                } // end if dirty
    
                data.state.space.refresh();
                let _ = data.display.flush_clients();
    
                // Send wl_callback.done() for any pending frame requests.
                // Mesa's Vulkan WSI calls wl_surface.frame() during present and
                // then waits for wl_callback.done() via wl_display_dispatch_queue().
                // Without this, vkQueuePresentKHR returns VK_ERROR_DEVICE_LOST (-4)
                // on Frame 1+ because mywima never sends the frame callback.
                data.state.send_frames(start_time.elapsed().as_millis() as u32);
                let _ = data.display.flush_clients();
    
                if dirty {
                    self.frame_count += 1;
                }
                if self.frame_count == 1 || self.last_print.elapsed().as_secs() >= 10 {
                    self.last_print = std::time::Instant::now();
                    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
                    let last_in = *last_input_ms.lock().unwrap();
                    let since_input = if last_in > 0 { now_ms - last_in } else { 0 };
                    println!(
                        "[kms] t={}s renders={} | mapped: {} | since_input={}ms libinput_cb={}",
                        (now_ms - start_ms) / 1000,
                        self.frame_count,
                        data.state.space.elements().count(),
                        since_input,
                        *total_input_seen.lock().unwrap()
                    );
                }
    }
}
