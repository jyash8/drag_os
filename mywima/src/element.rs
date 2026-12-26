use std::env::var;
use std::fs::File;
use std::ops::Bound;
use std::time::Duration;
use std::{
    collections::{BTreeMap, HashMap},
    io::Read,
};

use smithay::backend::renderer::element::AsRenderElements;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::gles::element::PixelShaderElement;
use smithay::backend::renderer::{Color32F, ImportAll, RendererSuper};
use smithay::render_elements;
use smithay::utils::{Clock, Monotonic, Physical, Point, Scale};
use smithay::{
    backend::allocator::Fourcc,
    backend::renderer::{ImportMem, Renderer, Texture, element::texture::TextureBuffer},
    input::pointer::{CursorIcon, CursorImageStatus},
    utils::Transform,
};
use xcursor::{CursorTheme, parser::parse_xcursor};

/// The animated images for one named cursor. An xcursor file may contain an
/// animation (for example a spinner), so images are keyed by their cumulative
/// delay in milliseconds.
struct CursorFrames<T: Texture> {
    frames: BTreeMap<u64, (TextureBuffer<T>, Point<i32, Physical>)>,
    total_delay: u64,
}

impl<T: Texture> CursorFrames<T> {
    fn image_at(&self, now_ms: u64) -> Option<&(TextureBuffer<T>, Point<i32, Physical>)> {
        // `total_delay == 0` for a static cursor; the `max(1)` avoids a
        // division by zero and still selects the first (delay 0) image.
        let delay = now_ms % self.total_delay.max(1);
        self.frames
            .range((Bound::Included(delay), Bound::Unbounded))
            .next()
            .map(|(_, v)| v)
            .or_else(|| self.frames.iter().next().map(|(_, v)| v))
    }
}

/// Every named cursor the compositor can be asked to draw. Loaded eagerly at
/// startup: the list is small and fixed, and eager loading keeps
/// `render_elements(&self)` free of interior mutability.
const NAMED_CURSORS: &[CursorIcon] = &[
    CursorIcon::Default,
    CursorIcon::ContextMenu,
    CursorIcon::Help,
    CursorIcon::Pointer,
    CursorIcon::Progress,
    CursorIcon::Wait,
    CursorIcon::Cell,
    CursorIcon::Crosshair,
    CursorIcon::Text,
    CursorIcon::VerticalText,
    CursorIcon::Alias,
    CursorIcon::Copy,
    CursorIcon::Move,
    CursorIcon::NoDrop,
    CursorIcon::NotAllowed,
    CursorIcon::Grab,
    CursorIcon::Grabbing,
    CursorIcon::EResize,
    CursorIcon::NResize,
    CursorIcon::NeResize,
    CursorIcon::NwResize,
    CursorIcon::SResize,
    CursorIcon::SeResize,
    CursorIcon::SwResize,
    CursorIcon::WResize,
    CursorIcon::EwResize,
    CursorIcon::NsResize,
    CursorIcon::NeswResize,
    CursorIcon::NwseResize,
    CursorIcon::ColResize,
    CursorIcon::RowResize,
    CursorIcon::AllScroll,
    CursorIcon::ZoomIn,
    CursorIcon::ZoomOut,
    CursorIcon::DndAsk,
    CursorIcon::AllResize,
];

/// Legacy X11 names for themes that predate the W3C cursor-name spec (or that
/// ship both). Tried in order after `CursorIcon::name()`.
fn legacy_cursor_names(icon: CursorIcon) -> &'static [&'static str] {
    match icon {
        CursorIcon::Default => &["left_ptr"],
        CursorIcon::Pointer => &["hand2", "hand1"],
        CursorIcon::Text => &["xterm"],
        CursorIcon::Grab => &["hand1", "openhand"],
        CursorIcon::Grabbing => &["hand1", "closedhand"],
        CursorIcon::Move => &["fleur"],
        CursorIcon::Help => &["question_arrow"],
        CursorIcon::Crosshair => &["cross"],
        CursorIcon::Wait => &["watch"],
        CursorIcon::EResize => &["right_side"],
        CursorIcon::WResize => &["left_side"],
        CursorIcon::NResize => &["top_side"],
        CursorIcon::SResize => &["bottom_side"],
        CursorIcon::NeResize => &["top_right_corner"],
        CursorIcon::NwResize => &["top_left_corner"],
        CursorIcon::SeResize => &["bottom_right_corner"],
        CursorIcon::SwResize => &["bottom_left_corner"],
        _ => &[],
    }
}

/// Load one named cursor (trying `names` in order) into GPU textures. Returns
/// `None` if the theme has no usable image under any of the names.
fn load_cursor_frames<R, T>(
    renderer: &mut R,
    theme: &CursorTheme,
    size: i32,
    names: &[&str],
) -> Option<CursorFrames<T>>
where
    R: Renderer<TextureId = T> + ImportMem,
    T: Texture,
{
    for name in names {
        let Some(path) = theme.load_icon(name) else {
            continue;
        };
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        let mut data = Vec::new();
        if file.read_to_end(&mut data).is_err() {
            continue;
        }
        let Some(images) = parse_xcursor(&data) else {
            continue;
        };
        // Prefer images at the requested size; fall back to whatever the
        // theme ships so the cursor is at least visible.
        let mut selected: Vec<_> = images
            .iter()
            .filter(|i| i.width == size as u32 && i.height == size as u32)
            .collect();
        if selected.is_empty() {
            selected = images.iter().collect();
        }
        let mut frames = BTreeMap::new();
        let mut total_delay = 0u64;
        for image in selected {
            total_delay += image.delay as u64;
            let hotspot = Point::<i32, Physical>::from((image.xhot as i32, image.yhot as i32));
            let texture = match renderer.import_memory(
                image.pixels_rgba.as_slice(),
                Fourcc::Abgr8888,
                (image.width as i32, image.height as i32).into(),
                false,
            ) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let texture_buffer =
                TextureBuffer::from_texture(renderer, texture, 1, Transform::Normal, None);
            frames.insert(total_delay, (texture_buffer, hotspot));
        }
        if frames.is_empty() {
            continue;
        }
        return Some(CursorFrames {
            frames,
            total_delay,
        });
    }
    None
}

/// Built-in fallback cursor (a simple arrow), used when the xcursor theme
/// has no usable default. A compositor must not die because an icon theme is
/// missing from the image: without this, a theme-less root filesystem panics
/// startup (`xcursor theme has no usable default cursor`) and the desktop
/// never comes up.
fn fallback_cursor_frames<R, T>(renderer: &mut R) -> Option<CursorFrames<T>>
where
    R: Renderer<TextureId = T> + ImportMem,
    T: Texture,
{
    const W: usize = 18;
    const H: usize = 18;
    // 0xAARRGGBB words, the xcursor convention the theme path also hands to
    // import_memory as Abgr8888.
    let mut px = [0u32; W * H];
    for y in 0..H {
        let w = (y / 2 + 1).min(W);
        for x in 0..w {
            px[y * W + x] = if x + 1 == w || y + 1 == H {
                0xFF00_0000
            } else {
                0xFFFF_FFFF
            };
        }
    }
    // SAFETY: reading a live, fully initialised [u32; W*H] as bytes is
    // always valid (u32 alignment covers u8, no padding for u32 arrays);
    // the slice does not outlive `px` (used only inside this call).
    let bytes: &[u8] = unsafe { core::slice::from_raw_parts(px.as_ptr() as *const u8, W * H * 4) };
    let texture = renderer
        .import_memory(bytes, Fourcc::Abgr8888, (W as i32, H as i32).into(), false)
        .ok()?;
    let buffer = TextureBuffer::from_texture(renderer, texture, 1, Transform::Normal, None);
    let mut frames = BTreeMap::new();
    frames.insert(0u64, (buffer, Point::<i32, Physical>::from((0, 0))));
    Some(CursorFrames { frames, total_delay: 0 })
}

pub struct PointerElement<T: Texture> {
    /// Named cursors loaded from the active xcursor theme, keyed by icon.
    icons: HashMap<CursorIcon, CursorFrames<T>>,
    /// Used when the requested icon is missing from the theme.
    fallback: CursorFrames<T>,
    current_delay: u64,
    status: CursorImageStatus,
}

impl<T: Texture> PointerElement<T> {
    pub fn new<R>(renderer: &mut R) -> Self
    where
        R: Renderer<TextureId = T> + ImportMem,
    {
        // Get the xcursor theme. For example there might be a light and dark theme of cursors.
        let theme = var("XCURSOR_THEME").unwrap_or_else(|_| "default".into());

        // Get the xcursor size. The options are 24, 32, 48, 64, with the default normally being
        // 24px.
        let size = var("XCURSOR_SIZE")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(24);

        let cursor_theme = CursorTheme::load(&theme);

        // The default arrow is mandatory; without it there is no sane fallback
        // and every named cursor would be invisible.
        let fallback =
            load_cursor_frames::<R, T>(renderer, &cursor_theme, size, &["default", "left_ptr"])
                .or_else(|| fallback_cursor_frames::<R, T>(renderer))
                .expect("no cursor at all: theme empty and built-in import failed");

        // Load every named cursor the compositor can request, so a client's
        // `set_cursor(text/pointer/...)` is honoured rather than collapsing to
        // the default arrow.
        let mut icons = HashMap::new();
        for &icon in NAMED_CURSORS {
            let legacy = legacy_cursor_names(icon);
            let mut names: Vec<&str> = Vec::with_capacity(1 + legacy.len());
            names.push(icon.name());
            names.extend_from_slice(legacy);
            if let Some(frames) = load_cursor_frames::<R, T>(renderer, &cursor_theme, size, &names)
            {
                icons.insert(icon, frames);
            }
        }

        Self {
            icons,
            fallback,
            current_delay: 0,
            status: CursorImageStatus::Named(CursorIcon::Default),
        }
    }

    pub fn set_current_delay(&mut self, clock: &Clock<Monotonic>) {
        // The position in the cursor animation is derived from the clock in
        // `image_at`, so animated cursors (spinners) stay in sync while static
        // ones always select their first image.
        self.current_delay = Duration::from(clock.now()).as_millis() as u64;
    }

    pub fn set_status(&mut self, status: CursorImageStatus) {
        self.status = status;
    }
}

// This macro combines the two possible elements into one, a WaylandSurfaceRenderElement which
// is provided by the client, or the TextureRenderElement which is the default cursor.
render_elements! {
    pub PointerRenderElement<R> where
        R: ImportAll;
    Surface=WaylandSurfaceRenderElement<R>,
    Texture=TextureRenderElement<<R as RendererSuper>::TextureId>,
}

// Implement the AsRenderElements which determines which of the elements should be rendered, the
// default cursor or the cursor provided by the client.
impl<T: Texture + Clone + 'static, R> AsRenderElements<R> for PointerElement<T>
where
    R: Renderer<TextureId = T> + ImportAll,
{
    type RenderElement = PointerRenderElement<R>;

    fn render_elements<E>(
        &self,
        renderer: &mut R,
        location: Point<i32, Physical>,
        scale: Scale<f64>,
        alpha: f32,
    ) -> Vec<E>
    where
        E: From<PointerRenderElement<R>>,
    {
        match &self.status {
            CursorImageStatus::Hidden => vec![],
            CursorImageStatus::Named(icon) => {
                let frames = self.icons.get(icon).unwrap_or(&self.fallback);
                if let Some((texture, hotspot)) = frames.image_at(self.current_delay) {
                    let render_loc = (location - *hotspot).to_f64();
                    let element =
                        PointerRenderElement::<R>::from(TextureRenderElement::from_texture_buffer(
                            render_loc,
                            texture,
                            None,
                            None,
                            None,
                            smithay::backend::renderer::element::Kind::Cursor,
                        ))
                        .into();

                    vec![element]
                } else {
                    vec![]
                }
            }
            CursorImageStatus::Surface(surface) => {
                let hotspot = smithay::wayland::compositor::with_states(surface, |states| {
                    states
                        .data_map
                        .get::<std::sync::Mutex<smithay::input::pointer::CursorImageAttributes>>()
                        .map(|attr| attr.lock().unwrap().hotspot)
                })
                .unwrap_or_default();

                let render_loc = location - hotspot.to_f64().to_physical(scale).to_i32_round();

                // Return the elements from the surface provided by the client.
                render_elements_from_surface_tree(
                    renderer,
                    surface,
                    render_loc,
                    scale,
                    alpha,
                    smithay::backend::renderer::element::Kind::Cursor,
                )
                .into_iter()
                .map(E::from)
                .collect()
            }
        }
    }
}

use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::GlesTexture;
use smithay::utils::{Buffer, Logical, Rectangle, Size};

pub static DEFAULT_WALLPAPER_BYTES: &[u8] = include_bytes!("assets/default_wallpaper.jpg");

pub fn load_wallpaper<R>(
    renderer: &mut R,
    path: Option<&str>,
    _target_size: Size<i32, Physical>,
) -> Option<(TextureBuffer<<R as RendererSuper>::TextureId>, Size<i32, Buffer>)>
where
    R: Renderer + ImportMem,
{
    let img = if let Some(path_str) = path {
        let resolved_path = if let Some(stripped) = path_str.strip_prefix("~/") {
            if let Ok(home) = std::env::var("HOME") {
                format!("{}/{}", home, stripped)
            } else {
                path_str.to_string()
            }
        } else {
            path_str.to_string()
        };

        match image::open(&resolved_path) {
            Ok(loaded) => {
                let img = loaded.to_rgba8();
                if img.width() != 1280 || img.height() != 800 {
                    let resized = image::imageops::resize(&img, 1280, 800, image::imageops::FilterType::Triangle);
                    image::RgbaImage::from_raw(1280, 800, resized.into_raw()).unwrap()
                } else {
                    img
                }
            }
            Err(err) => {
                eprintln!("Failed to open wallpaper {:?}: {}. Using embedded wallpaper.", resolved_path, err);
                match image::load_from_memory(DEFAULT_WALLPAPER_BYTES) {
                    Ok(img) => {
                        let img = img.to_rgba8();
                        let resized = image::imageops::resize(&img, 1280, 800, image::imageops::FilterType::Triangle);
                        image::RgbaImage::from_raw(1280, 800, resized.into_raw()).unwrap()
                    }
                    Err(e) => {
                        eprintln!("Failed to load embedded wallpaper: {:?}. Using solid fallback.", e);
                        image::RgbaImage::from_pixel(1280, 800, image::Rgba([30, 30, 46, 255]))
                    }
                }
            }
        }
    } else {
        match image::load_from_memory(DEFAULT_WALLPAPER_BYTES) {
            Ok(img) => {
                let img = img.to_rgba8();
                let resized = image::imageops::resize(&img, 1280, 800, image::imageops::FilterType::Triangle);
                image::RgbaImage::from_raw(1280, 800, resized.into_raw()).unwrap()
            }
            Err(e) => {
                eprintln!("Failed to load embedded wallpaper: {:?}. Using solid fallback.", e);
                image::RgbaImage::from_pixel(1280, 800, image::Rgba([30, 30, 46, 255]))
            }
        }
    };

    let size: Size<i32, Buffer> = (img.width() as i32, img.height() as i32).into();
    println!("[wallpaper] Loading wallpaper: {}x{} img {:?}", size.w, size.h, size);
    // Force flush for debugcon visibility
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let texture = match renderer.import_memory(
        img.as_raw().as_slice(),
        Fourcc::Abgr8888,
        (size.w, size.h).into(),
        false,
    ) {
        Ok(t) => {
            println!("[wallpaper] Successfully imported wallpaper texture into OpenGL! (Abgr8888)");
            let _ = std::io::stdout().flush();
            t
        }
        Err(e) => {
            eprintln!("[wallpaper] Abgr8888 import failed {:?}, trying Argb8888", e);
            let _ = std::io::stderr().flush();
            match renderer.import_memory(
                img.as_raw().as_slice(),
                Fourcc::Argb8888,
                (size.w, size.h).into(),
                false,
            ) {
                Ok(t2) => {
                    println!("[wallpaper] Successfully imported with Argb8888 fallback");
                    let _ = std::io::stdout().flush();
                    t2
                }
                Err(e2) => {
                    eprintln!("[wallpaper] Argb8888 also failed {:?}, trying Xrgb8888 for virgl", e2);
                    let _ = std::io::stderr().flush();
                    match renderer.import_memory(
                        img.as_raw().as_slice(),
                        Fourcc::Xrgb8888,
                        (size.w, size.h).into(),
                        false,
                    ) {
                        Ok(t3) => {
                            println!("[wallpaper] Successfully imported with Xrgb8888 (virgl)");
                            let _ = std::io::stdout().flush();
                            t3
                        }
                        Err(e3) => {
                            eprintln!("[wallpaper] import failed {:?} / {:?} / {:?}, falling back to clear", e, e2, e3);
                            let _ = std::io::stderr().flush();
                            return None;
                        }
                    }
                }
            }
        }
    };

    drop(img);

    let buffer = TextureBuffer::from_texture(
        renderer,
        texture,
        1,
        Transform::Normal,
        None,
    );

    Some((buffer, size))
}

pub fn create_wallpaper_element<T: Texture + Clone + 'static>(
    buffer: &TextureBuffer<T>,
    img_size: Size<i32, Buffer>,
    output_size: Size<i32, Logical>,
) -> TextureRenderElement<T> {
    let img_w = img_size.w as f64;
    let img_h = img_size.h as f64;
    let out_w = output_size.w as f64;
    let out_h = output_size.h as f64;

    let (src_x, src_y, src_w, src_h) = if img_w > 0.0 && img_h > 0.0 && out_w > 0.0 && out_h > 0.0 {
        let img_aspect = img_w / img_h;
        let out_aspect = out_w / out_h;

        if img_aspect > out_aspect {
            // Image is wider than output -> crop left and right
            let crop_w = img_h * out_aspect;
            ((img_w - crop_w) / 2.0, 0.0, crop_w, img_h)
        } else {
            // Image is taller than output -> crop top and bottom
            let crop_h = img_w / out_aspect;
            (0.0, (img_h - crop_h) / 2.0, img_w, crop_h)
        }
    } else {
        (0.0, 0.0, img_w, img_h)
    };

    let src = Rectangle::new((src_x, src_y).into(), (src_w, src_h).into());

    TextureRenderElement::from_texture_buffer(
        (0.0, 0.0),
        buffer,
        None,
        Some(src),
        Some(output_size),
        Kind::Unspecified,
    )
}


// Atlas for rendering simple text (time and labels)
const FONT_ATLAS: &[u8] = include_bytes!("assets/termfont.bin");

struct FontAtlas {
    lo: u16,
    cell_w: usize,
    cell_h: usize,
    off: usize,
}

impl FontAtlas {
    fn parse() -> Self {
        let rd = |o: usize| u16::from_le_bytes([FONT_ATLAS[o], FONT_ATLAS[o + 1]]) as usize;
        assert!(&FONT_ATLAS[0..4] == b"TFNT", "bad termfont magic");
        Self { lo: rd(4) as u16, cell_w: rd(8), cell_h: rd(10), off: 12 }
    }

    fn glyph(&self, ch: u8) -> &[u8] {
        if (ch as usize) < (self.lo as usize) {
            return &[];
        }
        let idx = (ch as usize) - (self.lo as usize);
        let stride = 4 + self.cell_w * self.cell_h;
        let o = self.off + idx * stride;
        if o + 4 + self.cell_w * self.cell_h <= FONT_ATLAS.len() {
            &FONT_ATLAS[o + 4..o + 4 + self.cell_w * self.cell_h]
        } else {
            &[]
        }
    }
}

/// The rasterised pixels of a piece of text.
///
/// The *rasterisation* is the expensive part (a font lookup and a blend per
/// pixel); the upload to the GPU is a memcpy. So the pixels are cached and
/// re-uploaded for every frame.
///
/// The GPU texture itself must NOT be cached: the renderer owns it and may
/// evict it, which leaves the cached handle pointing at freed memory and
/// crashes the compositor the next time it is used.
#[derive(Clone)]
pub struct RasterText {
    pub text: String,
    pub pixels: Vec<u8>,
    pub size: Size<i32, Logical>,
}

impl RasterText {
    pub fn rasterize(text: &str, fg_color: (u8, u8, u8), bg_color: (u8, u8, u8, u8)) -> Option<RasterText> {
        let atlas = FontAtlas::parse();
        // Render one glyph per *character*, not per byte: multi-byte UTF-8
        // (em-dash, en-dash, maths etc.) must not advance the cursor by a
        // byte cell (which leaves narrow/zero-width glyphs and corrupts the
        // bounding box). Glyphs are indexed by their low code unit; anything
        // outside the font (glyph returns empty) is rendered as a space, so the
        // width always matches the number of glyphs we know how to draw.
        let chars: Vec<char> = text.chars().collect();
        let unaligned_width = (chars.len() * atlas.cell_w) as i32;
        let height = atlas.cell_h as i32;

        if unaligned_width == 0 || height == 0 {
            return None;
        }

        // Align width to a multiple of 16 pixels (16 * 4 bytes = 64 bytes stride)
        // to prevent VirGL/GLES pitch-alignment texture shearing.
        let width = (unaligned_width + 15) & !15;

        let mut pixels = vec![0u8; (width * height * 4) as usize];

        // Background fill (transparent by default for titlebar text).
        for y in 0..height {
            for x in 0..width {
                let idx = ((y * width + x) * 4) as usize;
                pixels[idx] = bg_color.0;     // R
                pixels[idx + 1] = bg_color.1; // G
                pixels[idx + 2] = bg_color.2; // B
                pixels[idx + 3] = bg_color.3; // A
            }
        }

        let map_char = |c: char| -> u8 {
            match c {
                c if (c as u32) >= 32 && (c as u32) <= 126 => c as u8,
                '─' | '━' => b'-',
                '│' | '┃' => b'|',
                '┌' | '┏' | '╔' | '╭' => b'+',
                '┐' | '┓' | '╗' | '╮' => b'+',
                '└' | '┗' | '╚' | '╰' => b'+',
                '┘' | '┛' | '╝' | '╯' => b'+',
                '├' | '┣' | '╠' => b'+',
                '┤' | '┫' | '╣' => b'+',
                '┬' | '┳' | '╦' => b'+',
                '┴' | '┻' | '╩' => b'+',
                '┼' | '╋' | '╬' => b'+',
                '•' | '·' => b'*',
                '…' => b'.',
                '“' | '”' => b'"',
                '‘' | '’' => b'\'',
                '→' | '►' => b'>',
                '←' | '◄' => b'<',
                _ => b' ',
            }
        };

        // Render characters
        for (i, &ch) in chars.iter().enumerate() {
            let glyph = atlas.glyph(map_char(ch));
            if glyph.len() != atlas.cell_w * atlas.cell_h {
                continue;
            }
            let gx = (i * atlas.cell_w) as i32;
            for gy in 0..atlas.cell_h as i32 {
                for fx in 0..atlas.cell_w as i32 {
                    let a = glyph[(gy as usize) * atlas.cell_w + fx as usize] as u32;
                    if a > 0 {
                        let px = gx + fx;
                        let py = gy;
                        let idx = ((py * width + px) * 4) as usize;

                        let bg_a = pixels[idx + 3] as u32;
                        let out_a = (a + bg_a * (255 - a) / 255).min(255);

                        let r = ((fg_color.0 as u32 * a + pixels[idx] as u32 * (255 - a)) / 255).min(255) as u8;
                        let g = ((fg_color.1 as u32 * a + pixels[idx + 1] as u32 * (255 - a)) / 255).min(255) as u8;
                        let b = ((fg_color.2 as u32 * a + pixels[idx + 2] as u32 * (255 - a)) / 255).min(255) as u8;

                        pixels[idx] = r;
                        pixels[idx + 1] = g;
                        pixels[idx + 2] = b;
                        pixels[idx + 3] = out_a as u8;
                    }
                }
            }
        }

        Some(RasterText {
            text: text.to_string(),
            pixels,
            size: Size::from((width, height)),
        })
    }

    /// Upload the pixels and wrap them in a texture buffer.
    pub fn upload<R>(&self, renderer: &mut R) -> Option<TextureBuffer<<R as RendererSuper>::TextureId>>
    where
        R: Renderer + ImportMem,
    {
        let texture = renderer
            .import_memory(
                &self.pixels,
                Fourcc::Abgr8888,
                (self.size.w, self.size.h).into(),
                false,
            )
            .ok()?;
        Some(TextureBuffer::from_texture(
            renderer,
            texture,
            1,
            Transform::Normal,
            None,
        ))
    }
}

pub fn render_text_to_texture<R>(
    renderer: &mut R,
    text: &str,
    fg_color: (u8, u8, u8),
    bg_color: (u8, u8, u8, u8),
) -> Option<(TextureBuffer<<R as RendererSuper>::TextureId>, Size<i32, Logical>)>
where
    R: Renderer + ImportMem,
{
    let raster = RasterText::rasterize(text, fg_color, bg_color)?;
    let buffer = raster.upload(renderer)?;
    Some((buffer, raster.size))
}


/// The cached window title text raster.
///
/// The window title is re-rasterized only when the title string changes.
/// Glyphs are uploaded to the GPU fresh per frame to prevent virgl texture desync.
pub struct TitleText {
    pub title: String,
    pub title_raster: Option<RasterText>,
}

impl Default for TitleText {
    fn default() -> Self {
        Self::new()
    }
}

impl TitleText {
    pub fn new() -> Self {
        Self {
            title: String::new(),
            title_raster: None,
        }
    }

    pub fn build(_renderer: &mut GlesRenderer, title: &str, cached: Option<&TitleText>) -> TitleText {
        if let Some(c) = cached {
            if c.title == title {
                return TitleText {
                    title: c.title.clone(),
                    title_raster: c.title_raster.clone(),
                };
            }
        }
        let safe_title: String = title.chars().map(|c| {
            if c.is_ascii_graphic() || c == ' ' { c } else { ' ' }
        }).collect();
        let title_raster = if safe_title.is_empty() {
            None
        } else {
            RasterText::rasterize(&safe_title, (224, 224, 224), (0, 0, 0, 0))
        };
        TitleText {
            title: title.to_string(),
            title_raster,
        }
    }
}

/// Render a themed icon centered at `(center_x, center_y)` as a render element.
///
/// The PNG is decoded and cached once (see `crate::icons`); only the GPU
/// upload happens per frame. Falls back to `None` (caller decides) when the
/// icon is missing or unloadable.
pub fn create_icon_element(
    renderer: &mut GlesRenderer,
    name: &str,
    size: u32,
    center_x: i32,
    center_y: i32,
) -> Option<MyRenderElement> {
    let icon = crate::icons::get_icon(name, size)?;
    let w = icon.width as i32;
    let h = icon.height as i32;
    let texture = renderer
        .import_memory(icon.rgba.as_slice(), Fourcc::Abgr8888, (w, h).into(), false)
        .ok()?;
    let buf = TextureBuffer::from_texture(renderer, texture, 1, Transform::Normal, None);
    let x = center_x - w / 2;
    let y = center_y - h / 2;
    Some(MyRenderElement::from(TextureRenderElement::from_texture_buffer(
        (x as f64, y as f64),
        &buf,
        None,
        None,
        Some(Size::from((w, h))),
        Kind::Unspecified,
    )))
}

pub fn create_titlebar_elements(
    renderer: &mut GlesRenderer,
    x: i32,
    y: i32,
    w: i32,
    text: &TitleText,
    config: &crate::config::Config,
) -> Vec<MyRenderElement> {
    let h = 30;
    let mut elems: Vec<MyRenderElement> = Vec::new();

    let btn_w = 26;
    let btn_size = 20;
    let btn_pad_y = (h - btn_size) / 2;
    let close_x = x + w - btn_w;
    let max_x = close_x - btn_w;
    let min_x = max_x - btn_w;

    // 1. Front-most text/glyphs (smithay is front-to-back):
    // Window title text (left side, with padding)
    if let Some(raster) = text.title_raster.as_ref() {
        if let Some(buf) = raster.upload(renderer) {
            let size = raster.size;
            let tx = x + 12;
            let ty = y + (h - size.h) / 2;
            elems.push(MyRenderElement::from(
                TextureRenderElement::from_texture_buffer(
                    (tx as f64, ty as f64),
                    &buf,
                    None,
                    None,
                    Some(size),
                    Kind::Unspecified,
                ),
            ));
        }
    }

    // Minimize button icon
    if let Some(elem) = create_icon_element(renderer, "window-minimize", 14, min_x + btn_w / 2, y + h / 2) {
        elems.push(elem);
    }

    // Maximize button icon
    if let Some(elem) = create_icon_element(renderer, "window-maximize", 14, max_x + btn_w / 2, y + h / 2) {
        elems.push(elem);
    }

    // Close button icon
    if let Some(elem) = create_icon_element(renderer, "window-close", 14, close_x + btn_w / 2, y + h / 2) {
        elems.push(elem);
    }

    // 2. Material 3 circular/pill button backgrounds
    let err_color = crate::config::parse_hex_color32f(&config.theme.error, 1.0);
    let surf_high = crate::config::parse_hex_color32f(&config.theme.surface_container_high, 1.0);
    let surf_highest = crate::config::parse_hex_color32f(&config.theme.surface_container_highest, 1.0);
    let surf_container = crate::config::parse_hex_color32f(&config.theme.surface_container, 1.0);

    for (bx, col) in [
        (close_x + (btn_w - btn_size) / 2, err_color),
        (max_x + (btn_w - btn_size) / 2, surf_highest),
        (min_x + (btn_w - btn_size) / 2, surf_high),
    ] {
        elems.push(MyRenderElement::from(crate::renderer::RoundedBoxShader::element(
            renderer,
            smithay::utils::Rectangle::new((bx, y + btn_pad_y).into(), (btn_size, btn_size).into()),
            col,
            (btn_size as f32) * 0.5,
            1.0,
        )));
    }

    // 3. Title bar background (Material 3 surface_container matching border_radius)
    elems.push(MyRenderElement::from(crate::renderer::RoundedBoxShader::element(
        renderer,
        smithay::utils::Rectangle::new((x, y).into(), (w, h).into()),
        surf_container,
        config.border_radius.max(0) as f32,
        1.0,
    )));

    elems
}

// Window decoration hit-testing state.
#[derive(Debug, Clone)]
pub struct WindowDecoration {
    pub titlebar_rect: (i32, i32, i32, i32), // x, y, w, h
    pub close_btn_rect: (i32, i32, i32, i32), // x, y, w, h
    pub window: smithay::desktop::Window,
}

pub fn create_button_label_element<R>(
    renderer: &mut R,
    output_size: Size<i32, Logical>,
    label: &str,
) -> Option<TextureRenderElement<<R as RendererSuper>::TextureId>>
where
    R: Renderer + ImportMem,
    <R as RendererSuper>::TextureId: Clone,
{
    let (buffer, size) = render_text_to_texture(
        renderer,
        label,
        (224, 224, 224), // Material on-surface
        (69, 71, 90, 0),  // Transparent background
    )?;

    let x = 10 + (90 - size.w) / 2;
    let y = output_size.h - 30 + (30 - size.h) / 2;

    Some(TextureRenderElement::from_texture_buffer(
        (x as f64, y as f64),
        &buffer,
        None,
        None,
        Some(size),
        Kind::Unspecified,
    ))
}

use smithay::backend::renderer::element::Wrap;

// Combine all render element types into one.
// GlesRenderer must be used because PixelShaderElement does not have a generic implementation.
render_elements! {
    pub MyRenderElement<=GlesRenderer>;
    Pointer=PointerRenderElement<GlesRenderer>,
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    Window=Wrap<WaylandSurfaceRenderElement<GlesRenderer>>,
    Pixel=PixelShaderElement,
    Texture=TextureRenderElement<GlesTexture>,
    Solid=SolidColorRenderElement,
}
