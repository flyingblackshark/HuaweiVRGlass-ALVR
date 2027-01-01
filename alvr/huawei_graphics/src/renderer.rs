use crate::{
    GL_TEXTURE_EXTERNAL_OES, HUAWEI_LOBBY_FRAGMENT_SHADER, HUAWEI_LOBBY_VERTEX_SHADER,
    HUAWEI_STREAM_FRAGMENT_SHADER, HUAWEI_STREAM_VERTEX_SHADER, HuaweiEglContext,
    ImportedHardwareBuffer, ck, create_program,
    lobby_texture::{HUAWEI_LOBBY_TEXTURE_SIDE, render_huawei_lobby_texture},
};
use alvr_common::glam::UVec2;
use glow::{self as gl, HasContext};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    rc::Rc,
};

struct HuaweiLobbyResources {
    program: gl::Program,
    texture: gl::Texture,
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
        }
    }

    pub fn update_hud_message(&self, message: &str) {
        let mut current_message = self.hud_message.borrow_mut();
        if current_message.as_str() != message {
            current_message.clear();
            current_message.push_str(message);
            self.hud_dirty.set(true);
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

            self.resources
                .replace(Some(HuaweiLobbyResources { program, texture }));
        }
    }

    fn update_texture_if_needed(&self) {
        if !self.hud_dirty.replace(false) {
            return;
        }

        let pixels = render_huawei_lobby_texture(&self.hud_message.borrow());
        let gl = &self.context.gl_context;
        let resources = self.resources.borrow();
        let resources = resources.as_ref().unwrap();

        unsafe {
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_texture(gl::TEXTURE_2D, Some(resources.texture)));
            ck!(gl.pixel_store_i32(gl::UNPACK_ALIGNMENT, 1));
            ck!(gl.tex_image_2d(
                gl::TEXTURE_2D,
                0,
                gl::RGBA as i32,
                HUAWEI_LOBBY_TEXTURE_SIDE as i32,
                HUAWEI_LOBBY_TEXTURE_SIDE as i32,
                0,
                gl::RGBA,
                gl::UNSIGNED_BYTE,
                gl::PixelUnpackData::Slice(Some(&pixels)),
            ));
        }
    }

    pub fn render_view(&self, _eye: usize) {
        let gl = &self.context.gl_context;

        unsafe {
            gl.disable(gl::SCISSOR_TEST);
            gl.viewport(
                0,
                0,
                self.view_resolution.x as i32,
                self.view_resolution.y as i32,
            );
            gl.color_mask(true, true, true, true);
            gl.clear_color(0.027, 0.078, 0.118, 1.0);
            gl.clear(gl::COLOR_BUFFER_BIT);

            self.ensure_resources();
            self.update_texture_if_needed();
            let resources = self.resources.borrow();
            let resources = resources.as_ref().unwrap();
            gl.use_program(Some(resources.program));
            gl.active_texture(gl::TEXTURE0);
            gl.bind_texture(gl::TEXTURE_2D, Some(resources.texture));
            gl.bind_sampler(0, None);
            gl.disable(gl::DEPTH_TEST);
            gl.disable(gl::CULL_FACE);
            gl.disable(gl::BLEND);
            gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4);
            gl.flush();
        }
    }
}

struct HuaweiStreamResources {
    program: gl::Program,
    view_idx_uloc: gl::UniformLocation,
    surface_texture: gl::Texture,
}

/// Stream renderer for Huawei's legacy framebuffer-on-acquire path with dual-eye `AHardwareBuffer`
/// reuse across eye 0 and eye 1.
pub struct HuaweiStreamRenderer {
    context: Rc<HuaweiEglContext>,
    view_resolution: UVec2,
    fix_limited_range: bool,
    resources: RefCell<Option<HuaweiStreamResources>>,
    imported_frame: RefCell<Option<ImportedHardwareBuffer>>,
}

impl HuaweiStreamRenderer {
    pub fn new(
        context: Rc<HuaweiEglContext>,
        view_resolution: UVec2,
        fix_limited_range: bool,
    ) -> Self {
        Self {
            context,
            view_resolution,
            fix_limited_range,
            resources: RefCell::new(None),
            imported_frame: RefCell::new(None),
        }
    }

    fn ensure_resources(&self) {
        if self.resources.borrow().is_some() {
            return;
        }

        let gl = &self.context.gl_context;

        let mut fragment_lines: Vec<&str> = HUAWEI_STREAM_FRAGMENT_SHADER.lines().collect();
        if self.fix_limited_range {
            fragment_lines.insert(1, "#line 0 1\n#define FIX_LIMITED_RANGE");
        }

        let program = create_program(gl, HUAWEI_STREAM_VERTEX_SHADER, &fragment_lines.join("\n"));

        unsafe {
            let surface_texture = ck!(gl.create_texture().unwrap());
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

            if eye == 0
                && let Some(stale_import) = self.imported_frame.borrow_mut().take()
            {
                self.context.release_imported_hardware_buffer(stale_import);
            }

            if hardware_buffer.is_null() {
                gl.clear_color(0.02, 0.24, 0.32, 1.0);
                gl.clear(gl::COLOR_BUFFER_BIT);
            } else {
                self.ensure_resources();
                let resources = self.resources.borrow();
                let resources = resources.as_ref().unwrap();

                if self.imported_frame.borrow().is_none() {
                    self.imported_frame
                        .replace(self.context.import_ahardwarebuffer_to_texture(
                            hardware_buffer,
                            resources.surface_texture,
                        ));
                }

                ck!(gl.use_program(Some(resources.program)));
                ck!(gl.active_texture(gl::TEXTURE0));
                ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(resources.surface_texture)));
                ck!(gl.bind_sampler(0, None));
                ck!(gl.uniform_1_i32(Some(&resources.view_idx_uloc), eye as i32));
                ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
            }

            gl.flush();

            if eye == 1
                && let Some(imported_frame) = self.imported_frame.borrow_mut().take()
            {
                self.context
                    .release_imported_hardware_buffer(imported_frame);
            }
        }
    }
}
