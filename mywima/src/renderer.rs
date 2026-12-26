use std::{collections::HashMap, sync::Mutex};

use smithay::{
    backend::renderer::gles::{
        GlesPixelProgram, GlesRenderer, Uniform, UniformName, UniformType,
        element::PixelShaderElement,
    },
    utils::{Logical, Rectangle},
};

const BORDER_SHADER: &str = include_str!("shaders/border_frag.glsl");

const ROUNDED_BOX_SHADER: &str = r#"
precision mediump float;
uniform vec2 u_resolution;
uniform vec4 u_color;
uniform float u_radius;
uniform float u_softness;
varying vec2 v_coords;

float rounded_box_sdf(vec2 p, vec2 b, float r) {
    vec2 d = abs(p) - b + vec2(r);
    return min(max(d.x, d.y), 0.0) + length(max(d, 0.0)) - r;
}

void main() {
    vec2 p = (v_coords - 0.5) * u_resolution;
    vec2 half_size = u_resolution * 0.5;
    float r = clamp(u_radius, 0.0, min(half_size.x, half_size.y));
    float soft = max(u_softness, 0.75);
    float d = rounded_box_sdf(p, half_size - vec2(soft * 0.5), r);
    float alpha = 1.0 - smoothstep(-soft * 0.5, soft * 0.5, d);
    if (alpha <= 0.005) {
        discard;
    }
    float out_a = u_color.a * alpha;
    gl_FragColor = vec4(u_color.rgb * out_a, out_a);
}
"#;

// Define a struct that holds a pixel shader. This struct
// will be stored in the data of the EGL rendering context.
pub struct BorderShader(pub GlesPixelProgram);
pub struct RoundedBoxShader(pub GlesPixelProgram);

/// `MYWIMA_DAMAGE_LIMIT=0` (or `false`) restores the old behaviour of minting
/// a fresh element (and with it a fresh `Element::Id`) on every frame, for A/B
/// measurement on DragOS. Default is ON: everything it gates is keyed by all
/// values that reach the GPU, so a cache hit is pixel-identical to a miss.
pub fn damage_limit_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MYWIMA_DAMAGE_LIMIT")
            .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
            .unwrap_or(true)
    })
}

/// Every value that reaches a pixel-shader element's uniforms, packed into a
/// hashable key. Geometry is stored as raw components because the shader is
/// resolution-dependent (`u_resolution`), so a different rect is a different
/// element even when the shader program is the same.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ShaderElementKey {
    RoundedBox {
        area: (i32, i32, i32, i32),
        color: [u32; 4],
        radius: u32,
        softness: u32,
    },
    Border {
        area: (i32, i32, i32, i32),
        alpha: u32,
        color: u32,
        thickness: u32,
        radius: u32,
    },
}

fn rect_key(geo: Rectangle<i32, Logical>) -> (i32, i32, i32, i32) {
    (geo.loc.x, geo.loc.y, geo.size.w, geo.size.h)
}

/// Cache of created shader elements, stored on the EGL context so it dies with
/// the renderer context its program handles belong to. Re-using an element
/// keeps its `Element::Id` stable: smithay's damage tracker then sees "same
/// element, no new commit" instead of "new element" and does not damage the
/// whole geometry every frame. Bounded; a miss after a clear only costs one
/// full-damage frame.
struct ShaderElementCache(Mutex<HashMap<ShaderElementKey, PixelShaderElement>>);

const SHADER_ELEMENT_CACHE_CAP: usize = 256;

fn cached_shader_element(
    renderer: &GlesRenderer,
    key: ShaderElementKey,
    create: impl FnOnce() -> PixelShaderElement,
) -> PixelShaderElement {
    if !damage_limit_enabled() {
        return create();
    }
    let Some(cache) = renderer.egl_context().user_data().get::<ShaderElementCache>() else {
        return create();
    };
    let mut cache = cache.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(element) = cache.get(&key) {
        return element.clone();
    }
    let element = create();
    if cache.len() >= SHADER_ELEMENT_CACHE_CAP {
        cache.clear();
    }
    cache.insert(key, element.clone());
    element
}

impl RoundedBoxShader {
    pub fn element(
        renderer: &GlesRenderer,
        geo: Rectangle<i32, Logical>,
        color: smithay::backend::renderer::Color32F,
        radius: f32,
        softness: f32,
    ) -> PixelShaderElement {
        let key = ShaderElementKey::RoundedBox {
            area: rect_key(geo),
            color: color.components().map(f32::to_bits),
            radius: radius.to_bits(),
            softness: softness.to_bits(),
        };
        cached_shader_element(renderer, key, || {
            let program = renderer
                .egl_context()
                .user_data()
                .get::<RoundedBoxShader>()
                .unwrap()
                .0
                .clone();
            let point = geo.size.to_point();
            PixelShaderElement::new(
                program,
                geo,
                None,
                1.0,
                vec![
                    Uniform::new("u_resolution", (point.x as f32, point.y as f32)),
                    Uniform::new(
                        "u_color",
                        (color.r(), color.g(), color.b(), color.a()),
                    ),
                    Uniform::new("u_radius", radius),
                    Uniform::new("u_softness", softness),
                ],
                Default::default(),
            )
        })
    }
}

impl BorderShader {
    pub fn element(
        renderer: &GlesRenderer,
        geo: Rectangle<i32, Logical>,
        alpha: f32,
        border_color: u32,
        border_thickness: f32,
        border_radius: f32,
    ) -> PixelShaderElement {
        let key = ShaderElementKey::Border {
            area: rect_key(geo),
            alpha: alpha.to_bits(),
            color: border_color,
            thickness: border_thickness.to_bits(),
            radius: border_radius.to_bits(),
        };
        cached_shader_element(renderer, key, || {
            // Retrieve shader from EGL rendering context.
            let program = renderer
                .egl_context()
                .user_data()
                .get::<BorderShader>()
                .unwrap()
                .0
                .clone();

            let point = geo.size.to_point();

            let red = (border_color >> 16 & 255) as f32 / 255.0;
            let green = (border_color >> 8 & 255) as f32 / 255.0;
            let blue = (border_color & 255) as f32 / 255.0;

            PixelShaderElement::new(
                program,
                geo,
                None,
                alpha,
                vec![
                    Uniform::new("u_resolution", (point.x as f32, point.y as f32)),
                    Uniform::new("border_color", (red, green, blue)),
                    Uniform::new("border_thickness", border_thickness),
                    Uniform::new("border_radius", border_radius),
                ],
                Default::default(),
            )
        })
    }
}

pub fn compile_shaders(renderer: &mut GlesRenderer) {
    // Compile GLSL file into pixel shader.
    let border_shader = renderer
        .compile_custom_pixel_shader(
            BORDER_SHADER,
            &[
                UniformName::new("u_resolution", UniformType::_2f),
                UniformName::new("border_color", UniformType::_3f),
                UniformName::new("border_thickness", UniformType::_1f),
                UniformName::new("border_radius", UniformType::_1f),
            ],
        )
        .unwrap();

    // Save pixel shader in EGL rendering context.
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| BorderShader(border_shader));

    let rounded_shader = renderer
        .compile_custom_pixel_shader(
            ROUNDED_BOX_SHADER,
            &[
                UniformName::new("u_resolution", UniformType::_2f),
                UniformName::new("u_color", UniformType::_4f),
                UniformName::new("u_radius", UniformType::_1f),
                UniformName::new("u_softness", UniformType::_1f),
            ],
        )
        .unwrap();

    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| RoundedBoxShader(rounded_shader));

    // Element identity cache (see `cached_shader_element`).
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| ShaderElementCache(Mutex::new(HashMap::new())));
}
