use crate::{
    GL_TEXTURE_EXTERNAL_OES, HUAWEI_LOBBY_FRAGMENT_SHADER, HUAWEI_LOBBY_VERTEX_SHADER,
    HUAWEI_STREAM_VERTEX_SHADER, HuaweiEglContext, ck, create_program,
    ffe::build_huawei_stream_fragment_shader,
    lobby_texture::{HUAWEI_LOBBY_TEXTURE_SIDE, render_huawei_lobby_texture},
    post_draw_invalidation_attachments, pre_draw_invalidation_attachments,
};
use alvr_common::{AlvrFoveatedEncodingParams, glam::UVec2};
use glow::{self as gl, HasContext};
use khronos_egl as egl;
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    rc::Rc,
};

unsafe fn resolve_is_default_fbo(gl: &gl::Context, cache: &Cell<Option<bool>>) -> bool {
    match cache.get() {
        Some(v) => v,
        None => {
            // Query framebuffer binding only once to avoid per-frame GLES pipeline stalls.
            let is_default = unsafe { gl.get_parameter_i32(gl::FRAMEBUFFER_BINDING) == 0 };
            cache.set(Some(is_default));
            is_default
        }
    }
}

struct HuaweiLobbyResources {
    program: gl::Program,
    texture: gl::Texture,
    texture_allocated: bool,
}

/// Lobby renderer for Huawei's legacy OpenXR runtime.
///
/// HVRSDK 3.5.x returns zero from `xrEnumerateSwapchainImages` and binds an internal framebuffer
/// from `xrAcquireSwapchainImage`. This renderer draws directly into that active framebuffer.
pub struct HuaweiFramebufferRenderer {
    context: Rc<HuaweiEglContext>,
    view_resolution: UVec2,
    resources: RefCell<Option<HuaweiLobbyResources>>,
    hud_message: RefCell<String>,
    hud_dirty: Cell<bool>,
    cached_is_default_fbo: Cell<Option<bool>>,
}

impl HuaweiFramebufferRenderer {
    pub fn new(
        context: Rc<HuaweiEglContext>,
        view_resolution: UVec2,
        initial_hud_message: &str,
    ) -> Self {
        Self {
            context,
            view_resolution,
            resources: RefCell::new(None),
            hud_message: RefCell::new(initial_hud_message.to_owned()),
            hud_dirty: Cell::new(true),
            cached_is_default_fbo: Cell::new(None),
        }
    }

    pub fn update_hud_message(&self, message: &str) -> bool {
        let mut current_message = self.hud_message.borrow_mut();
        if current_message.as_str() != message {
            current_message.clear();
            current_message.push_str(message);
            self.hud_dirty.set(true);
            true
        } else {
            false
        }
    }

    fn ensure_resources(&self) {
        if self.resources.borrow().is_some() {
            return;
        }

        let gl = &self.context.gl_context;
        let program = create_program(gl, HUAWEI_LOBBY_VERTEX_SHADER, HUAWEI_LOBBY_FRAGMENT_SHADER);

        unsafe {
            let texture = ck!(gl.create_texture().unwrap());
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_texture(gl::TEXTURE_2D, Some(texture)));
            ck!(gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::LINEAR as i32));
            ck!(gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32));
            ck!(gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as i32));
            ck!(gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as i32));
            ck!(gl.use_program(Some(program)));
            let sampler = ck!(gl.get_uniform_location(program, "lobby_texture")).unwrap();
            ck!(gl.uniform_1_i32(Some(&sampler), 0));

            self.resources.replace(Some(HuaweiLobbyResources {
                program,
                texture,
                texture_allocated: false,
            }));
        }
    }

    fn update_texture_if_needed(&self) {
        if !self.hud_dirty.replace(false) {
            return;
        }

        let pixels = render_huawei_lobby_texture(&self.hud_message.borrow());
        let gl = &self.context.gl_context;
        let mut resources = self.resources.borrow_mut();
        let resources = resources.as_mut().unwrap();

        unsafe {
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_texture(gl::TEXTURE_2D, Some(resources.texture)));
            ck!(gl.pixel_store_i32(gl::UNPACK_ALIGNMENT, 1));
            if resources.texture_allocated {
                ck!(gl.tex_sub_image_2d(
                    gl::TEXTURE_2D,
                    0,
                    0,
                    0,
                    HUAWEI_LOBBY_TEXTURE_SIDE as i32,
                    HUAWEI_LOBBY_TEXTURE_SIDE as i32,
                    gl::RGBA,
                    gl::UNSIGNED_BYTE,
                    gl::PixelUnpackData::Slice(Some(&pixels)),
                ));
            } else {
                ck!(gl.tex_image_2d(
                    gl::TEXTURE_2D,
                    0,
                    gl::RGBA8 as i32,
                    HUAWEI_LOBBY_TEXTURE_SIDE as i32,
                    HUAWEI_LOBBY_TEXTURE_SIDE as i32,
                    0,
                    gl::RGBA,
                    gl::UNSIGNED_BYTE,
                    gl::PixelUnpackData::Slice(Some(&pixels)),
                ));
                resources.texture_allocated = true;
            }
        }
    }

    pub fn render_view(&self, _eye: usize) {
        let gl = &self.context.gl_context;

        unsafe {
            let is_default_fbo = resolve_is_default_fbo(gl, &self.cached_is_default_fbo);

            gl.disable(gl::SCISSOR_TEST);
            gl.disable(gl::STENCIL_TEST);
            gl.disable(gl::DEPTH_TEST);
            gl.disable(gl::CULL_FACE);
            gl.disable(gl::BLEND);
            gl.viewport(
                0,
                0,
                self.view_resolution.x as i32,
                self.view_resolution.y as i32,
            );
            gl.color_mask(true, true, true, true);

            self.ensure_resources();
            self.update_texture_if_needed();
            let resources = self.resources.borrow();
            let resources = resources.as_ref().unwrap();

            ck!(gl.invalidate_framebuffer(
                gl::DRAW_FRAMEBUFFER,
                &pre_draw_invalidation_attachments(is_default_fbo),
            ));
            ck!(gl.use_program(Some(resources.program)));
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_texture(gl::TEXTURE_2D, Some(resources.texture)));
            ck!(gl.bind_sampler(0, None));
            ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
            ck!(gl.invalidate_framebuffer(
                gl::DRAW_FRAMEBUFFER,
                &post_draw_invalidation_attachments(is_default_fbo),
            ));
        }
    }

    pub fn flush(&self) {
        unsafe {
            if self.context.has_current_egl_context() {
                self.context.gl_context.flush();
            }
        }
    }
}

impl Drop for HuaweiFramebufferRenderer {
    fn drop(&mut self) {
        unsafe {
            if self.context.has_current_egl_context()
                && let Some(resources) = self.resources.borrow_mut().take()
            {
                let gl = &self.context.gl_context;
                gl.delete_program(resources.program);
                gl.delete_texture(resources.texture);
            }
        }
    }
}

struct HuaweiStreamResources {
    program: gl::Program,
    view_idx_uloc: gl::UniformLocation,
    surface_texture: gl::Texture,
}

/// Stream renderer for Huawei's legacy framebuffer-on-acquire path.
///
/// Matches the proven per-frame `EGLImageKHR` import/release lifecycle (avoiding `AHardwareBuffer`
/// pinning against HiSilicon's tight OMX buffer pool and avoiding `glInvalidateFramebuffer` on
/// Huawei's shared-buffer FBO), with single-pass GLES FFE inverse-UV remapping.
pub struct HuaweiStreamRenderer {
    context: Rc<HuaweiEglContext>,
    base_view_resolution: UVec2,
    view_resolution: UVec2,
    foveated_encoding: Option<AlvrFoveatedEncodingParams>,
    fix_limited_range: bool,
    resources: RefCell<Option<HuaweiStreamResources>>,
    imported_image: Cell<Option<egl::EGLImage>>,
}

impl HuaweiStreamRenderer {
    pub fn new(
        context: Rc<HuaweiEglContext>,
        base_view_resolution: UVec2,
        target_view_resolution: UVec2,
        foveated_encoding: Option<AlvrFoveatedEncodingParams>,
        fix_limited_range: bool,
    ) -> Self {
        Self {
            context,
            base_view_resolution,
            view_resolution: target_view_resolution,
            foveated_encoding,
            fix_limited_range,
            resources: RefCell::new(None),
            imported_image: Cell::new(None),
        }
    }

    pub fn clear_hardware_buffer_cache(&self) {
        if let Some(image) = self.imported_image.take() {
            unsafe {
                self.context.destroy_hardware_buffer_image(image);
            }
        }
    }

    fn ensure_resources(&self) {
        if self.resources.borrow().is_some() {
            return;
        }

        let gl = &self.context.gl_context;
        let fragment_source = build_huawei_stream_fragment_shader(
            self.base_view_resolution,
            self.foveated_encoding,
            self.fix_limited_range,
        );
        let program = create_program(gl, HUAWEI_STREAM_VERTEX_SHADER, &fragment_source);

        unsafe {
            let surface_texture = ck!(gl.create_texture().unwrap());
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(surface_texture)));
            ck!(gl.tex_parameter_i32(
                GL_TEXTURE_EXTERNAL_OES,
                gl::TEXTURE_MIN_FILTER,
                gl::LINEAR as i32,
            ));
            ck!(gl.tex_parameter_i32(
                GL_TEXTURE_EXTERNAL_OES,
                gl::TEXTURE_MAG_FILTER,
                gl::LINEAR as i32,
            ));
            ck!(gl.tex_parameter_i32(
                GL_TEXTURE_EXTERNAL_OES,
                gl::TEXTURE_WRAP_S,
                gl::CLAMP_TO_EDGE as i32,
            ));
            ck!(gl.tex_parameter_i32(
                GL_TEXTURE_EXTERNAL_OES,
                gl::TEXTURE_WRAP_T,
                gl::CLAMP_TO_EDGE as i32,
            ));

            ck!(gl.use_program(Some(program)));
            if let Some(tex_uloc) = ck!(gl.get_uniform_location(program, "tex")) {
                ck!(gl.uniform_1_i32(Some(&tex_uloc), 0));
            }
            let view_idx_uloc = ck!(gl.get_uniform_location(program, "view_idx")).unwrap();

            self.resources.replace(Some(HuaweiStreamResources {
                program,
                view_idx_uloc,
                surface_texture,
            }));
        }
    }

    /// # Safety
    /// `hardware_buffer` must be null or point to a valid `AHardwareBuffer` owned by the decoder.
    /// The caller must invoke this only after acquiring and waiting for the corresponding eye.
    pub unsafe fn render_view(&self, hardware_buffer: *mut c_void, eye: usize) {
        let gl = &self.context.gl_context;

        unsafe {
            gl.disable(gl::SCISSOR_TEST);
            gl.disable(gl::STENCIL_TEST);
            gl.disable(gl::DEPTH_TEST);
            gl.disable(gl::CULL_FACE);
            gl.disable(gl::BLEND);
            gl.viewport(
                0,
                0,
                self.view_resolution.x as i32,
                self.view_resolution.y as i32,
            );
            gl.color_mask(true, true, true, true);

            if eye == 0 {
                self.clear_hardware_buffer_cache();
            }

            if hardware_buffer.is_null() {
                gl.clear_color(0.02, 0.24, 0.32, 1.0);
                gl.clear(gl::COLOR_BUFFER_BIT);
            } else {
                self.ensure_resources();
                let resources = self.resources.borrow();
                let resources = resources.as_ref().unwrap();

                let mut bound = self.imported_image.get().is_some();
                if !bound
                    && let Some(image) = self.context.create_hardware_buffer_image(hardware_buffer)
                {
                    self.context
                        .bind_hardware_buffer_image_to_texture(image, resources.surface_texture);
                    self.imported_image.set(Some(image));
                    bound = true;
                }

                if bound {
                    ck!(gl.use_program(Some(resources.program)));
                    ck!(gl.active_texture(gl::TEXTURE0));
                    ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(resources.surface_texture)));
                    ck!(gl.bind_sampler(0, None));
                    ck!(gl.uniform_1_i32(Some(&resources.view_idx_uloc), eye as i32));
                    ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                } else {
                    gl.clear_color(0.02, 0.24, 0.32, 1.0);
                    gl.clear(gl::COLOR_BUFFER_BIT);
                }
            }

            gl.flush();

            if eye == 1 {
                self.clear_hardware_buffer_cache();
            }
        }
    }
}

impl Drop for HuaweiStreamRenderer {
    fn drop(&mut self) {
        unsafe {
            if self.context.has_current_egl_context()
                && let Some(resources) = self.resources.borrow_mut().take()
            {
                let gl = &self.context.gl_context;
                gl.delete_program(resources.program);
                gl.delete_texture(resources.surface_texture);
            }
            self.clear_hardware_buffer_cache();
        }
    }
}
