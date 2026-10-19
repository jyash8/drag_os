use smithay::{
    backend::renderer::gles::{
        GlesPixelProgram, GlesRenderer, Uniform, UniformName, UniformType,
        element::PixelShaderElement,
    },
    utils::{Logical, Rectangle},
};

const BORDER_SHADER: &str = include_str!("shaders/border_frag.glsl");

// Define a struct that holds a pixel shader. This struct
// will be stored in the data of the EGL rendering context.
pub struct BorderShader(pub GlesPixelProgram);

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
}
