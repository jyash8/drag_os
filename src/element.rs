use std::env::var;
use std::fs::File;
use std::ops::Bound;
use std::time::Duration;
use std::{collections::BTreeMap, io::Read};

use smithay::backend::renderer::element::AsRenderElements;
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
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

pub struct PointerElement<T: Texture> {
    default: BTreeMap<u64, (TextureBuffer<T>, Point<i32, Physical>)>,
    total_delay: u64,
    current_delay: u64,
    status: CursorImageStatus,
}

impl<T: Texture> PointerElement<T> {
    pub fn new<R>(renderer: &mut R) -> Self
    where
        R: Renderer<TextureId = T> + ImportMem,
    {
        // Get the xcursor theme. For example there might be a light and dark theme of cursors.
        let theme = var("XCURSOR_THEME").ok().unwrap_or("default".into());

        // Get the xcursor size. The options are 24, 32, 48, 64, with the default normally being
        // 24px.
        let size = var("XCURSOR_SIZE")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(24);

        // Load the theme and get the default cursor of that theme.
        let cursor_theme = CursorTheme::load(&theme);
        let cursor_path = cursor_theme.load_icon("left_ptr").unwrap();

        // Open the xcursor file and read the data.
        let mut cursor_file = File::open(&cursor_path).unwrap();
        let mut cursor_data = vec![];
        cursor_file.read_to_end(&mut cursor_data).unwrap();

        // Parse the data into xcursor::parser::Image structs.
        let cursor_images = parse_xcursor(&cursor_data)
            .unwrap()
            .into_iter()
            .filter(move |image| image.width == size as u32 && image.height == size as u32);

        // xcursor can contain an animation of a cursor (for example a cursor with a spinner).
        // Each image can contain a delay, the time period until showing the next image of the
        // cursor animation, the total delay from the start is used as the key.
        let mut default = BTreeMap::new();

        // Loop through the xcursor images and insert it into the BTreeMap.
        let mut total_delay = 0;
        for image in cursor_images {
            // u64 should be plenty of room to store the delay.
            total_delay += image.delay as u64;

            let hotspot = Point::<i32, Physical>::from((image.xhot as i32, image.yhot as i32));

            // Generates and binds textures in OpenGL since it is using GLES2.
            let texture = renderer
                .import_memory(
                    image.pixels_rgba.as_slice(),
                    Fourcc::Abgr8888,
                    (size, size).into(),
                    false,
                )
                .unwrap();

            // A buffer that represents the texture and can be turned into a TextureRenderElement
            // which provides damage tracking. It can then be rendered as an element and stacked
            // on the output.
            let texture_buffer =
                TextureBuffer::from_texture(renderer, texture, 1, Transform::Normal, None);

            default.insert(total_delay, (texture_buffer, hotspot));
        }

        Self {
            default,
            total_delay,
            current_delay: 0,
            status: CursorImageStatus::Named(CursorIcon::Default),
        }
    }

    pub fn set_current_delay(&mut self, clock: &Clock<Monotonic>) {
        // Updates the current delay, meaning the current position in the xcursor animation. For
        // example if the current delay is 30ms, then the cursor image that has 30ms worth of
        // animation delay before it should be shown.
        let current_duration = Duration::from(clock.now());
        self.current_delay = self.total_delay % current_duration.as_millis() as u64;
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
            CursorImageStatus::Named(_) => {
                if let Some((_, (texture, hotspot))) = self
                    .default
                    .range((Bound::Included(self.current_delay), Bound::Unbounded))
                    .next()
                {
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

pub fn create_statusbar_element(
    _renderer: &GlesRenderer,
    output_size: Size<i32, Logical>,
) -> SolidColorRenderElement {
    let width = output_size.w;
    let height = 30;
    let y = output_size.h - height;
    // ponytail: solid fill via the stock solid-color element, not the custom
    // BorderShader program — truly opaque as intended (the shader's
    // thickness hack lands near 50% alpha) and one less moving part.
    let buf = SolidColorBuffer::new(
        (width, height),
        Color32F::new(30.0 / 255.0, 46.0 / 255.0, 46.0 / 255.0, 1.0),
    );
    SolidColorRenderElement::from_buffer(
        &buf,
        (0, y),
        (1.0, 1.0),
        1.0,
        Kind::Unspecified,
    )
}

pub fn create_terminal_button_elements(
    _renderer: &GlesRenderer,
    output_size: Size<i32, Logical>,
) -> Vec<MyRenderElement> {
    let height = 30;
    let y = output_size.h - height;
    let bx = 10;
    let by = y + 5;
    let bw = 90;
    let bh = 20;
    let mut elems: Vec<MyRenderElement> = Vec::new();

    // Button background
    let bg_buf = SolidColorBuffer::new(
        Size::from((bw, bh)),
        Color32F::new(69.0 / 255.0, 71.0 / 255.0, 90.0 / 255.0, 1.0),
    );
    elems.push(MyRenderElement::from(SolidColorRenderElement::from_buffer(
        &bg_buf,
        (bx, by),
        (1.0, 1.0),
        1.0,
        Kind::Unspecified,
    )));

    // Terminal window body
    let bw2 = 12i32;
    let bh2 = 12i32;
    let ix = bx + (bw - bw2) / 2;
    let iy = by + (bh - bh2) / 2;
    let body_buf = SolidColorBuffer::new(
        Size::from((bw2, bh2)),
        Color32F::new(30.0 / 255.0, 30.0 / 255.0, 46.0 / 255.0, 1.0),
    );
    elems.push(MyRenderElement::from(SolidColorRenderElement::from_buffer(
        &body_buf,
        (ix, iy),
        (1.0, 1.0),
        1.0,
        Kind::Unspecified,
    )));

    // Screen content
    let sw = 10i32;
    let sh = 10i32;
    let screen_buf = SolidColorBuffer::new(
        Size::from((sw, sh)),
        Color32F::new(205.0 / 255.0, 214.0 / 255.0, 244.0 / 255.0, 1.0),
    );
    elems.push(MyRenderElement::from(SolidColorRenderElement::from_buffer(
        &screen_buf,
        (ix + 1, iy + 1),
        (1.0, 1.0),
        1.0,
        Kind::Unspecified,
    )));

    // Prompt / cursor line
    let pw = 5i32;
    let ph = 1i32;
    let prompt_buf = SolidColorBuffer::new(
        Size::from((pw, ph)),
        Color32F::new(205.0 / 255.0, 214.0 / 255.0, 244.0 / 255.0, 1.0),
    );
    elems.push(MyRenderElement::from(SolidColorRenderElement::from_buffer(
        &prompt_buf,
        (ix + 4, iy + bh2 - 1),
        (1.0, 1.0),
        1.0,
        Kind::Unspecified,
    )));

    elems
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
        let idx = (ch as usize).saturating_sub(self.lo as usize);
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
        let width = (chars.len() * atlas.cell_w) as i32;
        let height = atlas.cell_h as i32;

        if width == 0 || height == 0 {
            return None;
        }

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

        // Render characters
        for (i, &ch) in chars.iter().enumerate() {
            let glyph = atlas.glyph(ch as u8);
            if glyph.len() != atlas.cell_w * atlas.cell_h {
                continue;
            }
            let gx = (i * atlas.cell_w) as i32;
            let glyph = atlas.glyph(ch as u8);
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

pub fn create_clock_element<R>(
    renderer: &mut R,
    output_size: Size<i32, Logical>,
    time_str: &str,
) -> Option<TextureRenderElement<<R as RendererSuper>::TextureId>>
where
    R: Renderer + ImportMem,
    <R as RendererSuper>::TextureId: Clone,
{
    let (buffer, size) = render_text_to_texture(
        renderer,
        time_str,
        (205, 214, 244), // Catppuccin text color
        (30, 30, 46, 0),  // Transparent background
    )?;

    let x = (output_size.w - size.w - 15).clamp(0, output_size.w);
    let y = (output_size.h - 30 + (30 - size.h) / 2).clamp(0, output_size.h);

    Some(TextureRenderElement::from_texture_buffer(
        (x as f64, y as f64),
        &buffer,
        None,
        None,
        Some(size),
        Kind::Unspecified,
    ))
}

/// The rasterised clock text.
///
/// The clock only changes once a second, so the rasterisation is cached and
/// only the upload is repeated. The GPU texture is *not* cached: the
/// renderer owns it and may evict it, which would leave a dangling handle.
pub struct ClockText {
    pub time: String,
    pub raster: Option<RasterText>,
}

impl ClockText {
    pub fn build(time: &str, cached: Option<&ClockText>) -> ClockText {
        if let Some(c) = cached {
            if c.time == time {
                return ClockText {
                    time: c.time.clone(),
                    raster: c.raster.as_ref().map(|r| RasterText {
                        text: r.text.clone(),
                        pixels: r.pixels.clone(),
                        size: r.size,
                    }),
                };
            }
        }
        ClockText {
            time: time.to_string(),
            raster: RasterText::rasterize(time, (205, 214, 244), (30, 30, 46, 0)),
        }
    }
}

pub fn create_clock_element_from_text<R>(
    renderer: &mut R,
    text: &ClockText,
    output_size: Size<i32, Logical>,
) -> Option<TextureRenderElement<<R as RendererSuper>::TextureId>>
where
    R: Renderer + ImportMem,
    <R as RendererSuper>::TextureId: Clone,
{
    let raster = text.raster.as_ref()?;
    let buffer = raster.upload(renderer)?;
    let size = raster.size;
    let x = (output_size.w - size.w - 15).clamp(0, output_size.w);
    let y = (output_size.h - 30 + (30 - size.h) / 2).clamp(0, output_size.h);
    Some(TextureRenderElement::from_texture_buffer(
        (x as f64, y as f64),
        &buffer,
        None,
        None,
        Some(size),
        Kind::Unspecified,
    ))
}

/// The rasterised text of a window title bar.
///
/// Rasterising text is expensive -- a font lookup and a blend per pixel --
/// and the title of a window hardly ever changes, so the *rasterisation* is
/// cached and only the (cheap) upload to the GPU is repeated for every
/// frame. The compositor draws a title bar for every window on every frame,
/// so re-rasterising the title and the close-button glyph each time was one
/// of the biggest per-frame costs.
pub struct TitleText {
    pub title: String,
    pub title_raster: Option<RasterText>,
    pub close_raster: Option<RasterText>,
}

impl TitleText {
    /// Rasterise the title and the close-button glyph. `cached` is reused
    /// when it already holds the same title.
    pub fn build(title: &str, cached: Option<&TitleText>) -> TitleText {
        if let Some(c) = cached {
            if c.title == title {
                return TitleText {
                    title: c.title.clone(),
                    title_raster: c.title_raster.as_ref().map(clone_raster),
                    close_raster: c.close_raster.as_ref().map(clone_raster),
                };
            }
        }
        // Sanitise the title to a subset the bitmap font actually
        // contains: a glyph whose byte index falls outside the font returns an
        // empty slice, which the raster skipped, leaving a blank gap but
        // more importantly mis-aligning the whole RasterText bounding box with
        // the visible glyphs. Replace anything non-ASCII with a space (so the
        // width we compute always matches the cells we draw) rather than
        // dropping it mid-string.
        let safe_title: String = title.chars().map(|c| {
            if c.is_ascii_graphic() || c == ' ' { c } else { ' ' }
        }).collect();
        let title_raster = if safe_title.is_empty() {
            None
        } else {
            RasterText::rasterize(&safe_title, (205, 214, 244), (0, 0, 0, 0))
        };
        let close_raster = RasterText::rasterize("\u{2715}", (255, 255, 255), (0, 0, 0, 0));
        TitleText {
            title: title.to_string(),
            title_raster,
            close_raster,
        }
    }
}

fn clone_raster(r: &RasterText) -> RasterText {
    RasterText {
        text: r.text.clone(),
        pixels: r.pixels.clone(),
        size: r.size,
    }
}

pub fn create_titlebar_elements(
    renderer: &mut GlesRenderer,
    x: i32,
    y: i32,
    w: i32,
    text: &TitleText,
) -> Vec<MyRenderElement> {
    let h = 30;
    let mut elems: Vec<MyRenderElement> = Vec::new();

    // Title bar background (dark catppuccin surface)
    let buf = SolidColorBuffer::new(
        Size::from((w as i32, h as i32)),
        Color32F::new(30.0 / 255.0, 46.0 / 255.0, 46.0 / 255.0, 1.0),
    );
    elems.push(MyRenderElement::from(SolidColorRenderElement::from_buffer(
        &buf,
        (x, y),
        (1.0, 1.0),
        1.0,
        Kind::Unspecified,
    )));

    // Close button: red square on the right side of the title bar
    let btn_w = 30;
    let btn_x = x + w - btn_w;
    let btn_buf = SolidColorBuffer::new(
        Size::from((btn_w as i32, h as i32)),
        Color32F::new(203.0 / 255.0, 49.0 / 255.0, 49.0 / 255.0, 1.0), // catppuccin red
    );
    elems.push(MyRenderElement::from(SolidColorRenderElement::from_buffer(
        &btn_buf,
        (btn_x, y),
        (1.0, 1.0),
        1.0,
        Kind::Unspecified,
    )));

    // Close button "X" glyph
    if let Some(raster) = text.close_raster.as_ref() {
        if let Some(buf) = raster.upload(renderer) {
            let tex_size = raster.size;
            let tx = btn_x + (btn_w - tex_size.w) / 2;
            let ty = y + (h - tex_size.h) / 2;
            elems.push(MyRenderElement::from(
                TextureRenderElement::from_texture_buffer(
                    (tx as f64, ty as f64),
                    &buf,
                    None,
                    None,
                    Some(tex_size),
                    Kind::Unspecified,
                ),
            ));
        }
    }

    // Window title text (left side, with padding)
    if let Some(raster) = text.title_raster.as_ref() {
        if let Some(buf) = raster.upload(renderer) {
            let tex_size = raster.size;
            let tx = x + 10;
            let ty = y + (h - tex_size.h) / 2;
            elems.push(MyRenderElement::from(
                TextureRenderElement::from_texture_buffer(
                    (tx as f64, ty as f64),
                    &buf,
                    None,
                    None,
                    Some(tex_size),
                    Kind::Unspecified,
                ),
            ));
        }
    }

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
        (205, 214, 244), // Catppuccin text color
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
