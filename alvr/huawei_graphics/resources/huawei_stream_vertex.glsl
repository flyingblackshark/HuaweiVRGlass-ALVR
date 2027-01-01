#version 300 es

out vec2 eye_uv;

void main() {
    vec2 screen_uv = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    gl_Position = vec4((screen_uv - 0.5) * 2.0, 0.0, 1.0);

    // MediaCodec's external texture is vertically inverted in Huawei's legacy
    // acquire-bound framebuffer path. Pass per-eye UVs so the fragment shader
    // can apply FFE inverse-UV remapping before packing into the stereo frame.
    eye_uv = vec2(screen_uv.x, 1.0 - screen_uv.y);
}
