use crate::{
    GL_TEXTURE_EXTERNAL_OES, HUAWEI_LOBBY_FRAGMENT_SHADER, HUAWEI_LOBBY_VERTEX_SHADER,
    HUAWEI_STREAM_FFE_VERTEX_SHADER, HUAWEI_STREAM_VERTEX_SHADER, HuaweiEglContext, ck,
    create_program,
    ffe::{
        FfeGridMesh, FfeGridVertex, FfeUniformData, FfeUniformState, build_ffe_grid_mesh,
        build_huawei_stream_fragment_shader, compute_stereo_eye_x_ranges,
    },
    lobby_texture::{HUAWEI_LOBBY_TEXTURE_SIDE, render_huawei_lobby_texture},
};
use alvr_common::{AlvrFoveatedEncodingParams, glam::UVec2};
use glow::{self as gl, HasContext};
use khronos_egl as egl;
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

struct FfeGridGpu {
    vao: gl::VertexArray,
    vbo: gl::Buffer,
    ibo: gl::Buffer,
    index_count: i32,
}

struct FfeUniformLocations {
    c1_c2: gl::UniformLocation,
    lo_hi_bound: gl::UniformLocation,
    lo_hi_bound_c: gl::UniformLocation,
    a_b_left: gl::UniformLocation,
    a_b_right: gl::UniformLocation,
    c_right_left_segs: gl::UniformLocation,
    eye_index: gl::UniformLocation,
}

enum HuaweiStreamGeometry {
    LinearQuad {
        eye_x_range_uloc: gl::UniformLocation,
        eye_x_ranges: [[f32; 2]; 2],
    },
    FfeGrid {
        mesh: FfeGridGpu,
        uniforms: FfeUniformLocations,
    },
}

struct HuaweiStreamResources {
    program: gl::Program,
    surface_texture: gl::Texture,
    geometry: HuaweiStreamGeometry,
}

unsafe fn slice_as_bytes<T>(slice: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}

unsafe fn upload_ffe_grid_mesh(gl: &gl::Context, mesh: &FfeGridMesh) -> FfeGridGpu {
    unsafe {
        let vao = ck!(gl.create_vertex_array().unwrap());
        let vbo = ck!(gl.create_buffer().unwrap());
        let ibo = ck!(gl.create_buffer().unwrap());

        ck!(gl.bind_vertex_array(Some(vao)));
        ck!(gl.bind_buffer(gl::ARRAY_BUFFER, Some(vbo)));
        ck!(gl.buffer_data_u8_slice(
            gl::ARRAY_BUFFER,
            slice_as_bytes(&mesh.vertices),
            gl::STATIC_DRAW,
        ));
        ck!(gl.bind_buffer(gl::ELEMENT_ARRAY_BUFFER, Some(ibo)));
        ck!(gl.buffer_data_u8_slice(
            gl::ELEMENT_ARRAY_BUFFER,
            slice_as_bytes(&mesh.indices),
            gl::STATIC_DRAW,
        ));

        let stride = std::mem::size_of::<FfeGridVertex>() as i32;
        ck!(gl.enable_vertex_attrib_array(0));
        ck!(gl.vertex_attrib_pointer_f32(0, 2, gl::FLOAT, false, stride, 0));

        // Unbind VAO before unbinding ELEMENT_ARRAY_BUFFER so the IBO stays attached to the VAO.
        ck!(gl.bind_vertex_array(None));
        ck!(gl.bind_buffer(gl::ARRAY_BUFFER, None));
        ck!(gl.bind_buffer(gl::ELEMENT_ARRAY_BUFFER, None));

        FfeGridGpu {
            vao,
            vbo,
            ibo,
            index_count: mesh.indices.len() as i32,
        }
    }
}

unsafe fn upload_ffe_eye_uniforms(
    gl: &gl::Context,
    locations: &FfeUniformLocations,
    data: &FfeUniformData,
) {
    let pack_pair = |left: [f32; 4], right: [f32; 4]| -> [f32; 8] {
        [
            left[0], left[1], left[2], left[3], right[0], right[1], right[2], right[3],
        ]
    };

    let c1_c2 = pack_pair(data.eyes[0].c1_c2, data.eyes[1].c1_c2);
    let lo_hi_bound = pack_pair(data.eyes[0].lo_hi_bound, data.eyes[1].lo_hi_bound);
    let lo_hi_bound_c = pack_pair(data.eyes[0].lo_hi_bound_c, data.eyes[1].lo_hi_bound_c);
    let a_b_left = pack_pair(data.eyes[0].a_b_left, data.eyes[1].a_b_left);
    let a_b_right = pack_pair(data.eyes[0].a_b_right, data.eyes[1].a_b_right);
    let c_right_left_segs = pack_pair(
        data.eyes[0].c_right_left_segs,
        data.eyes[1].c_right_left_segs,
    );

    unsafe {
        ck!(gl.uniform_4_f32_slice(Some(&locations.c1_c2), &c1_c2));
        ck!(gl.uniform_4_f32_slice(Some(&locations.lo_hi_bound), &lo_hi_bound));
        ck!(gl.uniform_4_f32_slice(Some(&locations.lo_hi_bound_c), &lo_hi_bound_c));
        ck!(gl.uniform_4_f32_slice(Some(&locations.a_b_left), &a_b_left));
        ck!(gl.uniform_4_f32_slice(Some(&locations.a_b_right), &a_b_right));
        ck!(gl.uniform_4_f32_slice(Some(&locations.c_right_left_segs), &c_right_left_segs));
    }
}

/// Stream renderer for Huawei's legacy framebuffer-on-acquire path.
///
/// Matches the proven per-frame `EGLImageKHR` import/release lifecycle (avoiding `AHardwareBuffer`
/// pinning against HiSilicon's tight OMX buffer pool) and clears the color attachment in
/// `render_view` instead of calling `glInvalidateFramebuffer` on Huawei's shared-buffer FBO (so
/// Mali-G76 TBDR can discard prior color tiles without preloading them), with vertex-stage stereo
/// UV packing and dynamic uniform-driven GLES FFE evaluation over a single static normalized grid
/// mesh.
pub struct HuaweiStreamRenderer {
    context: Rc<HuaweiEglContext>,
    base_view_resolution: UVec2,
    view_resolution: UVec2,
    foveated_encoding: Option<AlvrFoveatedEncodingParams>,
    ffe_uniform_state: RefCell<Option<FfeUniformState>>,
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
        let ffe_uniform_state = foveated_encoding.map(FfeUniformState::new);
        Self {
            context,
            base_view_resolution,
            view_resolution: target_view_resolution,
            foveated_encoding,
            ffe_uniform_state: RefCell::new(ffe_uniform_state),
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
        let fragment_source = build_huawei_stream_fragment_shader(self.fix_limited_range);
        let vertex_source = if self.foveated_encoding.is_some() {
            HUAWEI_STREAM_FFE_VERTEX_SHADER
        } else {
            HUAWEI_STREAM_VERTEX_SHADER
        };
        let program = create_program(gl, vertex_source, &fragment_source);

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

            let geometry = if self.foveated_encoding.is_some() {
                let grid_mesh = build_ffe_grid_mesh();
                let mesh = upload_ffe_grid_mesh(gl, &grid_mesh);

                let view_edge_ratio_uloc =
                    ck!(gl.get_uniform_location(program, "ffe_view_edge_ratio")).unwrap();
                let eye_x_bounds_uloc =
                    ck!(gl.get_uniform_location(program, "ffe_eye_x_bounds")).unwrap();
                let uniforms = FfeUniformLocations {
                    c1_c2: ck!(gl.get_uniform_location(program, "ffe_c1_c2")).unwrap(),
                    lo_hi_bound: ck!(gl.get_uniform_location(program, "ffe_lo_hi_bound")).unwrap(),
                    lo_hi_bound_c: ck!(gl.get_uniform_location(program, "ffe_lo_hi_bound_c"))
                        .unwrap(),
                    a_b_left: ck!(gl.get_uniform_location(program, "ffe_a_b_left")).unwrap(),
                    a_b_right: ck!(gl.get_uniform_location(program, "ffe_a_b_right")).unwrap(),
                    c_right_left_segs: ck!(
                        gl.get_uniform_location(program, "ffe_c_right_left_segs")
                    )
                    .unwrap(),
                    eye_index: ck!(gl.get_uniform_location(program, "eye_index")).unwrap(),
                };

                let state = self.ffe_uniform_state.borrow();
                let initial = state.as_ref().unwrap().uniforms();
                ck!(gl.uniform_4_f32(
                    Some(&view_edge_ratio_uloc),
                    initial.view_edge_ratio[0],
                    initial.view_edge_ratio[1],
                    initial.view_edge_ratio[2],
                    initial.view_edge_ratio[3],
                ));
                ck!(gl.uniform_2_f32(
                    Some(&eye_x_bounds_uloc),
                    initial.eye_x_bounds[0],
                    initial.eye_x_bounds[1],
                ));
                upload_ffe_eye_uniforms(gl, &uniforms, initial);

                HuaweiStreamGeometry::FfeGrid { mesh, uniforms }
            } else {
                let eye_x_range_uloc =
                    ck!(gl.get_uniform_location(program, "eye_x_range")).unwrap();
                let eye_x_ranges = compute_stereo_eye_x_ranges(self.base_view_resolution);
                HuaweiStreamGeometry::LinearQuad {
                    eye_x_range_uloc,
                    eye_x_ranges,
                }
            };

            self.resources.replace(Some(HuaweiStreamResources {
                program,
                surface_texture,
                geometry,
            }));
        }
    }

    /// Runtime foveation centers must already be encoder-aligned. `None` uses the negotiated centers.
    ///
    /// # Safety
    /// `hardware_buffer` must be null or point to a valid `AHardwareBuffer` owned by the decoder.
    /// The caller must invoke this only after acquiring and waiting for the corresponding eye.
    pub unsafe fn render_view(
        &self,
        hardware_buffer: *mut c_void,
        eye: usize,
        foveation_center_shifts: Option<[[f32; 2]; 2]>,
    ) {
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
                    gl.clear_color(0.0, 0.0, 0.0, 1.0);
                    gl.clear(gl::COLOR_BUFFER_BIT);
                    ck!(gl.use_program(Some(resources.program)));
                    ck!(gl.active_texture(gl::TEXTURE0));
                    ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(resources.surface_texture)));
                    ck!(gl.bind_sampler(0, None));
                    match &resources.geometry {
                        HuaweiStreamGeometry::LinearQuad {
                            eye_x_range_uloc,
                            eye_x_ranges,
                        } => {
                            let [x_min, x_max] = eye_x_ranges[eye];
                            ck!(gl.bind_vertex_array(None));
                            ck!(gl.uniform_2_f32(Some(eye_x_range_uloc), x_min, x_max));
                            ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                        }
                        HuaweiStreamGeometry::FfeGrid { mesh, uniforms } => {
                            if let Some(state) = self.ffe_uniform_state.borrow_mut().as_mut()
                                && state.update(foveation_center_shifts)
                            {
                                upload_ffe_eye_uniforms(gl, uniforms, state.uniforms());
                            }
                            ck!(gl.uniform_1_i32(Some(&uniforms.eye_index), eye as i32));
                            ck!(gl.bind_vertex_array(Some(mesh.vao)));
                            ck!(gl.draw_elements(
                                gl::TRIANGLES,
                                mesh.index_count,
                                gl::UNSIGNED_SHORT,
                                0,
                            ));
                            ck!(gl.bind_vertex_array(None));
                        }
                    }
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
                if let HuaweiStreamGeometry::FfeGrid { mesh, .. } = resources.geometry {
                    gl.bind_vertex_array(None);
                    gl.delete_vertex_array(mesh.vao);
                    gl.delete_buffer(mesh.vbo);
                    gl.delete_buffer(mesh.ibo);
                }
                gl.delete_program(resources.program);
                gl.delete_texture(resources.surface_texture);
            }
            self.clear_hardware_buffer_cache();
        }
    }
}
