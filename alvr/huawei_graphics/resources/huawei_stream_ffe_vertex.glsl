#version 300 es

layout(location = 0) in vec2 in_position;
layout(location = 1) in vec2 in_stereo_uv;

out highp vec2 stereo_uv;

void main() {
    gl_Position = vec4(in_position, 0.0, 1.0);
    stereo_uv = in_stereo_uv;
}
