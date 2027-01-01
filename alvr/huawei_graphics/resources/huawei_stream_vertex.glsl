#version 300 es

uniform vec2 eye_x_range;

out highp vec2 stereo_uv;

void main() {
    vec2 screen_uv = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    gl_Position = vec4((screen_uv - 0.5) * 2.0, 0.0, 1.0);

    // MediaCodec's external texture is vertically inverted in Huawei's legacy
    // acquire-bound framebuffer path. Emit [EYE_X_MIN, EYE_X_MAX]-clamped and
    // half-frame-packed stereo UVs here so the fragment shader samples directly.
    stereo_uv = vec2(
        mix(eye_x_range.x, eye_x_range.y, screen_uv.x),
        1.0 - screen_uv.y
    );
}
