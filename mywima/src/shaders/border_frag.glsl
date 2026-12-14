precision mediump float;
uniform vec2 u_resolution;
uniform vec3 border_color;
uniform float border_thickness;
uniform float border_radius;
varying vec2 v_coords;

// Signed distance to a 2D rounded box
float rounded_box_sdf(vec2 p, vec2 b, float r) {
    vec2 d = abs(p) - b + vec2(r);
    return min(max(d.x, d.y), 0.0) + length(max(d, 0.0)) - r;
}

void main() {
    vec2 p = (v_coords - 0.5) * u_resolution;
    vec2 half_size = u_resolution * 0.5;
    float r = clamp(border_radius, 0.0, min(half_size.x, half_size.y));

    // Outer rounded box distance
    float d_outer = rounded_box_sdf(p, half_size, r);
    if (d_outer > 1.0) {
        discard;
    }

    // Inner rounded box distance
    float inner_r = max(r - border_thickness, 0.0);
    vec2 inner_half_size = max(half_size - vec2(border_thickness), vec2(0.0));
    float d_inner = rounded_box_sdf(p, inner_half_size, inner_r);
    if (d_inner < -1.0) {
        discard;
    }

    // Anti-aliased border mask
    float alpha_outer = clamp(0.5 - d_outer, 0.0, 1.0);
    float alpha_inner = clamp(d_inner + 0.5, 0.0, 1.0);
    float alpha = alpha_outer * alpha_inner;

    if (alpha <= 0.01) {
        discard;
    }

    gl_FragColor = vec4(border_color * alpha, alpha);
}
