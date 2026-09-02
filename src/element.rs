use std::env::var;
use std::fs::File;
use std::ops::Bound;
use std::time::Duration;
use std::{collections::BTreeMap, io::Read};

use smithay::backend::renderer::element::AsRenderElements;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::gles::element::PixelShaderElement;
use smithay::backend::renderer::{ImportAll, RendererSuper};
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
                // ponytail: downscale large JPEG (3000x2000 -> 1280x800) before GLES import; large import = black 0xff000000
                if img.width() != 1280 || img.height() != 800 {
                    let resized = image::imageops::resize(&img, 1280, 800, image::imageops::FilterType::Triangle);
                    image::RgbaImage::from_raw(1280, 800, resized.into_raw()).unwrap()
                } else {
                    img
                }
            }
            Err(err) => {
                eprintln!("Failed to open wallpaper {:?}: {}. Using fallback wallpaper.", resolved_path, err);
                // ponytail: fallback solid mocha if file missing
                image::RgbaImage::from_pixel(1280, 800, image::Rgba([30, 30, 46, 255]))
            }
        }
    } else {
        // ponytail: no path -> solid mocha (already 1280x800)
        image::RgbaImage::from_pixel(1280, 800, image::Rgba([30, 30, 46, 255]))
    };

    let size: Size<i32, Buffer> = (img.width() as i32, img.height() as i32).into();
    println!("[wallpaper] Loading wallpaper: {}x{}", size.w, size.h);
    let texture = match renderer.import_memory(
        img.as_raw().as_slice(),
        Fourcc::Abgr8888,
        (size.w, size.h).into(),
        false,
    ) {
        Ok(t) => {
            println!("[wallpaper] Successfully imported wallpaper texture into OpenGL!");
            t
        }
        Err(e) => {
            eprintln!("[wallpaper] import failed {:?}, falling back to clear", e);
            return None;
        }
    };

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
}
