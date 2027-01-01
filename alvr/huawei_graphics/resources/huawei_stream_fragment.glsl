#version 300 es
#extension GL_OES_EGL_image_external_essl3 : enable

precision mediump float;
precision highp int;

uniform samplerExternalOES tex;
uniform int view_idx;

// Convert from limited colors to full
const float LIMITED_MIN = 16.0 / 255.0;
const float LIMITED_MAX = 235.0 / 255.0;

#ifndef EYE_X_MIN
#define EYE_X_MIN 0.0
#endif
#ifndef EYE_X_MAX
#define EYE_X_MAX 1.0
#endif

in highp vec2 eye_uv;
out vec4 out_color;

void main() {
    highp vec2 corrected_uv = eye_uv;

#ifdef ENABLE_FFE
    const highp vec2 view_size_ratio = vec2(VIEW_WIDTH_RATIO, VIEW_HEIGHT_RATIO);
    const highp vec2 edge_ratio = vec2(EDGE_X_RATIO, EDGE_Y_RATIO);

    highp vec2 c1 = (view_idx == 1) ? vec2(C1_R_X, C1_R_Y) : vec2(C1_L_X, C1_L_Y);
    const highp vec2 c2 = vec2(C2_X, C2_Y);
    highp vec2 lo_bound = (view_idx == 1) ? vec2(LO_BOUND_R_X, LO_BOUND_R_Y) : vec2(LO_BOUND_L_X, LO_BOUND_L_Y);
    highp vec2 hi_bound = (view_idx == 1) ? vec2(HI_BOUND_R_X, HI_BOUND_R_Y) : vec2(HI_BOUND_L_X, HI_BOUND_L_Y);

    highp vec2 a_left = (view_idx == 1) ? vec2(A_LEFT_R_X, A_LEFT_R_Y) : vec2(A_LEFT_L_X, A_LEFT_L_Y);
    highp vec2 b_left = (view_idx == 1) ? vec2(B_LEFT_R_X, B_LEFT_R_Y) : vec2(B_LEFT_L_X, B_LEFT_L_Y);

    highp vec2 a_right = (view_idx == 1) ? vec2(A_RIGHT_R_X, A_RIGHT_R_Y) : vec2(A_RIGHT_L_X, A_RIGHT_L_Y);
    highp vec2 b_right = (view_idx == 1) ? vec2(B_RIGHT_R_X, B_RIGHT_R_Y) : vec2(B_RIGHT_L_X, B_RIGHT_L_Y);
    highp vec2 c_right = (view_idx == 1) ? vec2(C_RIGHT_R_X, C_RIGHT_R_Y) : vec2(C_RIGHT_L_X, C_RIGHT_L_Y);

    if (view_idx == 1) {
        corrected_uv.x = 1.0 - corrected_uv.x;
    }

    if (corrected_uv.x < lo_bound.x) {
        highp float disc = max(b_left.x * b_left.x + 4.0 * a_left.x * corrected_uv.x, 0.0);
        corrected_uv.x = (-b_left.x + sqrt(disc)) / (2.0 * a_left.x);
    } else if (corrected_uv.x > hi_bound.x) {
        highp float disc = max(b_right.x * b_right.x - 4.0 * (c_right.x - a_right.x * corrected_uv.x), 0.0);
        corrected_uv.x = (-b_right.x + sqrt(disc)) / (2.0 * a_right.x);
    } else {
        corrected_uv.x = (corrected_uv.x - c1.x) * edge_ratio.x / c2.x;
    }

    if (corrected_uv.y < lo_bound.y) {
        highp float disc = max(b_left.y * b_left.y + 4.0 * a_left.y * corrected_uv.y, 0.0);
        corrected_uv.y = (-b_left.y + sqrt(disc)) / (2.0 * a_left.y);
    } else if (corrected_uv.y > hi_bound.y) {
        highp float disc = max(b_right.y * b_right.y - 4.0 * (c_right.y - a_right.y * corrected_uv.y), 0.0);
        corrected_uv.y = (-b_right.y + sqrt(disc)) / (2.0 * a_right.y);
    } else {
        corrected_uv.y = (corrected_uv.y - c1.y) * edge_ratio.y / c2.y;
    }

    corrected_uv *= view_size_ratio;

    if (view_idx == 1) {
        corrected_uv.x = 1.0 - corrected_uv.x;
    }
#endif

    corrected_uv.x = clamp(corrected_uv.x, EYE_X_MIN, EYE_X_MAX);
    corrected_uv.y = clamp(corrected_uv.y, 0.0, 1.0);

    highp vec2 stereo_uv = vec2((corrected_uv.x + float(view_idx)) * 0.5, corrected_uv.y);
    vec3 color = texture(tex, stereo_uv).rgb;
#ifdef FIX_LIMITED_RANGE
    color = LIMITED_MIN + ((LIMITED_MAX - LIMITED_MIN) * color);
#endif
    out_color = vec4(color, 1.0);
}
