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

impl RoundedBoxShader {
    pub fn element(
        renderer: &GlesRenderer,
        geo: Rectangle<i32, Logical>,
        color: smithay::backend::renderer::Color32F,
        radius: f32,
        softness: f32,
    ) -> PixelShaderElement {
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
}
