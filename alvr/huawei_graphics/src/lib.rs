#[cfg(target_os = "android")]
mod egl_context;
pub mod ffe;
pub mod lobby_texture;
#[cfg(target_os = "android")]
mod renderer;

#[cfg(target_os = "android")]
pub use egl_context::*;
pub use ffe::*;
pub use lobby_texture::*;
#[cfg(target_os = "android")]
pub use renderer::*;

use glow::{self as gl, HasContext};

pub const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
pub const HUAWEI_LOBBY_VERTEX_SHADER: &str = include_str!("../resources/huawei_lobby_vertex.glsl");
pub const HUAWEI_LOBBY_FRAGMENT_SHADER: &str =
    include_str!("../resources/huawei_lobby_fragment.glsl");
pub const HUAWEI_STREAM_VERTEX_SHADER: &str =
    include_str!("../resources/huawei_stream_vertex.glsl");
pub const HUAWEI_STREAM_FRAGMENT_SHADER: &str =
    include_str!("../resources/huawei_stream_fragment.glsl");

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn pre_draw_invalidation_attachments(is_default_fbo: bool) -> [u32; 3] {
    if is_default_fbo {
        [gl::COLOR, gl::DEPTH, gl::STENCIL]
    } else {
        [
            gl::COLOR_ATTACHMENT0,
            gl::DEPTH_ATTACHMENT,
            gl::STENCIL_ATTACHMENT,
        ]
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn post_draw_invalidation_attachments(is_default_fbo: bool) -> [u32; 2] {
    if is_default_fbo {
        [gl::DEPTH, gl::STENCIL]
    } else {
        [gl::DEPTH_ATTACHMENT, gl::STENCIL_ATTACHMENT]
    }
}

pub fn check_error(gl: &gl::Context, message_context: &str) {
    let err = unsafe { gl.get_error() };
    if err != gl::NO_ERROR {
        alvr_common::error!("gl error {message_context} -> {err}");
        std::process::abort();
    }
}

#[cfg(target_os = "android")]
macro_rules! ck {
    ($gl_ctx:ident.$($gl_cmd:tt)*) => {{
        let res = $gl_ctx.$($gl_cmd)*;

        #[cfg(debug_assertions)]
        crate::check_error(&$gl_ctx, &format!("{}:{}: {}", file!(), line!(), stringify!($($gl_cmd)*)));

        res
    }};
}
#[cfg(target_os = "android")]
pub(crate) use ck;

#[cfg(target_os = "android")]
pub(crate) fn create_program(
    gl: &gl::Context,
    vertex_shader_source: &str,
    fragment_shader_source: &str,
) -> gl::Program {
    unsafe {
        let vertex_shader = ck!(gl.create_shader(gl::VERTEX_SHADER).unwrap());
        ck!(gl.shader_source(vertex_shader, vertex_shader_source));
        ck!(gl.compile_shader(vertex_shader));
        if !gl.get_shader_compile_status(vertex_shader) {
            panic!(
                "Failed to compile Huawei vertex shader: {}",
                gl.get_shader_info_log(vertex_shader)
            );
        }

        let fragment_shader = ck!(gl.create_shader(gl::FRAGMENT_SHADER).unwrap());
        ck!(gl.shader_source(fragment_shader, fragment_shader_source));
        ck!(gl.compile_shader(fragment_shader));
        if !gl.get_shader_compile_status(fragment_shader) {
            panic!(
                "Failed to compile Huawei fragment shader: {}",
                gl.get_shader_info_log(fragment_shader)
            );
        }

        let program = ck!(gl.create_program().unwrap());
        ck!(gl.attach_shader(program, vertex_shader));
        ck!(gl.attach_shader(program, fragment_shader));
        ck!(gl.link_program(program));
        if !gl.get_program_link_status(program) {
            panic!(
                "Failed to link Huawei shader program: {}",
                gl.get_program_info_log(program)
            );
        }

        ck!(gl.delete_shader(vertex_shader));
        ck!(gl.delete_shader(fragment_shader));

        program
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shaders_are_embedded_with_es300_headers() {
        for shader in [
            HUAWEI_LOBBY_VERTEX_SHADER,
            HUAWEI_LOBBY_FRAGMENT_SHADER,
            HUAWEI_STREAM_VERTEX_SHADER,
            HUAWEI_STREAM_FRAGMENT_SHADER,
        ] {
            assert!(shader.starts_with("#version 300 es"));
        }
        assert!(HUAWEI_LOBBY_VERTEX_SHADER.contains("precision highp float;"));
        assert!(HUAWEI_LOBBY_VERTEX_SHADER.contains("out vec2 uv;"));
        assert!(HUAWEI_LOBBY_FRAGMENT_SHADER.contains("precision mediump float;"));
        assert!(HUAWEI_LOBBY_FRAGMENT_SHADER.contains("in highp vec2 uv;"));
        assert!(HUAWEI_STREAM_FRAGMENT_SHADER.contains("FIX_LIMITED_RANGE"));
        assert!(HUAWEI_STREAM_FRAGMENT_SHADER.contains("precision mediump float;"));
        assert!(HUAWEI_STREAM_FRAGMENT_SHADER.contains("in highp vec2 eye_uv;"));
    }

    #[test]
    fn tbdr_invalidation_attachments_match_fbo_type() {
        assert_eq!(
            pre_draw_invalidation_attachments(true),
            [gl::COLOR, gl::DEPTH, gl::STENCIL]
        );
        assert_eq!(
            pre_draw_invalidation_attachments(false),
            [
                gl::COLOR_ATTACHMENT0,
                gl::DEPTH_ATTACHMENT,
                gl::STENCIL_ATTACHMENT,
            ]
        );
        assert_eq!(
            post_draw_invalidation_attachments(true),
            [gl::DEPTH, gl::STENCIL]
        );
        assert_eq!(
            post_draw_invalidation_attachments(false),
            [gl::DEPTH_ATTACHMENT, gl::STENCIL_ATTACHMENT]
        );
    }
}
