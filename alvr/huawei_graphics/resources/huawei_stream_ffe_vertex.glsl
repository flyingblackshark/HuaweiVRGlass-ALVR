#version 300 es
precision highp float;

const float TOTAL_PERIPHERAL_SEGMENTS = 60.0;
const float GRID_QUADS = TOTAL_PERIPHERAL_SEGMENTS + 1.0;

layout(location = 0) in vec2 in_grid_uv;

// (view_ratio.x, view_ratio.y, edge_ratio.x, edge_ratio.y)
uniform vec4 ffe_view_edge_ratio;
// (eye_x_min, eye_x_max) half-texel seam guard bounds in [0, 1]
uniform vec2 ffe_eye_x_bounds;
// Per-eye FFE constants (index 0 = left eye, index 1 = right eye)
uniform vec4 ffe_c1_c2[2];
uniform vec4 ffe_lo_hi_bound[2];
uniform vec4 ffe_lo_hi_bound_c[2];
uniform vec4 ffe_a_b_left[2];
uniform vec4 ffe_a_b_right[2];
uniform vec4 ffe_c_right_left_segs[2];
uniform int eye_index;

out highp vec2 stereo_uv;

float sample_axis_u(
    float grid_t,
    float lo_bound,
    float hi_bound,
    float lo_bound_c,
    float hi_bound_c,
    float a_left,
    float b_left,
    float a_right,
    float b_right,
    float c_right,
    float left_segs
) {
    float idx = floor(grid_t * GRID_QUADS + 0.5);
    if (idx <= 0.5) {
        return 0.0;
    }
    if (idx >= GRID_QUADS - 0.5) {
        return 1.0;
    }
    float lo = clamp(lo_bound, 0.0, 1.0);
    float hi = clamp(hi_bound, lo, 1.0);

    if (idx <= left_segs + 0.5) {
        if (left_segs > 0.5) {
            float t = clamp(idx / left_segs, 0.0, 1.0);
            if (abs(a_left) > 1e-6) {
                float v = lo_bound_c * t;
                return clamp(a_left * v * v + b_left * v, 0.0, lo);
            }
            return lo * t;
        }
        return 0.0;
    }

    float right_segs = TOTAL_PERIPHERAL_SEGMENTS - left_segs;
    if (right_segs > 0.5) {
        float t = clamp((idx - (left_segs + 1.0)) / right_segs, 0.0, 1.0);
        if (abs(a_right) > 1e-6) {
            float v = hi_bound_c + (1.0 - hi_bound_c) * t;
            return clamp(a_right * v * v + b_right * v + c_right / a_right, hi, 1.0);
        }
        return hi + (1.0 - hi) * t;
    }
    return 1.0;
}

float eval_inverse_ffe_1d(
    float u,
    float edge_ratio,
    float c1,
    float c2,
    float lo_bound,
    float hi_bound,
    float a_left,
    float b_left,
    float a_right,
    float b_right,
    float c_right
) {
    if (u < lo_bound && abs(a_left) > 1e-6) {
        float disc = max(b_left * b_left + 4.0 * a_left * u, 0.0);
        return (-b_left + sqrt(disc)) / (2.0 * a_left);
    } else if (u > hi_bound && abs(a_right) > 1e-6) {
        float disc = max(b_right * b_right - 4.0 * (c_right - a_right * u), 0.0);
        return (-b_right + sqrt(disc)) / (2.0 * a_right);
    } else {
        return (u - c1) * edge_ratio / c2;
    }
}

void main() {
    vec2 view_ratio = ffe_view_edge_ratio.xy;
    vec2 edge_ratio = ffe_view_edge_ratio.zw;

    vec4 c1_c2 = ffe_c1_c2[eye_index];
    vec4 lo_hi_bound = ffe_lo_hi_bound[eye_index];
    vec4 lo_hi_bound_c = ffe_lo_hi_bound_c[eye_index];
    vec4 a_b_left = ffe_a_b_left[eye_index];
    vec4 a_b_right = ffe_a_b_right[eye_index];
    vec4 c_right_left_segs = ffe_c_right_left_segs[eye_index];

    float grid_x = eye_index == 1 ? (1.0 - in_grid_uv.x) : in_grid_uv.x;
    float u_x = sample_axis_u(
        grid_x,
        lo_hi_bound.x,
        lo_hi_bound.z,
        lo_hi_bound_c.x,
        lo_hi_bound_c.z,
        a_b_left.x,
        a_b_left.z,
        a_b_right.x,
        a_b_right.z,
        c_right_left_segs.x,
        c_right_left_segs.z
    );
    float screen_x = eye_index == 1 ? (1.0 - u_x) : u_x;

    float grid_y = 1.0 - in_grid_uv.y;
    float u_y = sample_axis_u(
        grid_y,
        lo_hi_bound.y,
        lo_hi_bound.w,
        lo_hi_bound_c.y,
        lo_hi_bound_c.w,
        a_b_left.y,
        a_b_left.w,
        a_b_right.y,
        a_b_right.w,
        c_right_left_segs.y,
        c_right_left_segs.w
    );
    float screen_y = 1.0 - u_y;

    gl_Position = vec4(screen_x * 2.0 - 1.0, screen_y * 2.0 - 1.0, 0.0, 1.0);

    float corrected_x = eval_inverse_ffe_1d(
        u_x,
        edge_ratio.x,
        c1_c2.x,
        c1_c2.z,
        lo_hi_bound.x,
        lo_hi_bound.z,
        a_b_left.x,
        a_b_left.z,
        a_b_right.x,
        a_b_right.z,
        c_right_left_segs.x
    ) * view_ratio.x;
    if (eye_index == 1) {
        corrected_x = 1.0 - corrected_x;
    }
    corrected_x = clamp(corrected_x, ffe_eye_x_bounds.x, ffe_eye_x_bounds.y);

    float corrected_y = clamp(
        eval_inverse_ffe_1d(
            u_y,
            edge_ratio.y,
            c1_c2.y,
            c1_c2.w,
            lo_hi_bound.y,
            lo_hi_bound.w,
            a_b_left.y,
            a_b_left.w,
            a_b_right.y,
            a_b_right.w,
            c_right_left_segs.y
        ) * view_ratio.y,
        0.0,
        1.0
    );

    stereo_uv = vec2((corrected_x + float(eye_index)) * 0.5, corrected_y);
}

