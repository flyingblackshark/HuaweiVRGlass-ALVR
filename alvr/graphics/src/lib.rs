mod lobby;
mod staging;
mod stream;

pub use lobby::*;
pub use stream::*;

use alvr_common::{
    DeviceMotion, Fov, Pose,
    glam::{Mat4, UVec2, Vec4},
};
use glow::{self as gl, HasContext};
use khronos_egl as egl;
use std::{collections::VecDeque, ffi::c_void, ptr, rc::Rc};
use wgpu::{
    Device, Extent3d, Instance, Queue, Texture, TextureDescriptor, TextureDimension, TextureFormat,
    TextureUsages, TextureView,
};

pub const SDR_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
pub const SDR_FORMAT_GL: u32 = gl::RGBA8;
pub const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
pub const MAX_IMMEDIATE_SIZE: u32 = 128;

#[cfg(target_os = "android")]
#[link(name = "android")]
unsafe extern "C" {
    fn AHardwareBuffer_acquire(buffer: *const c_void);
    fn AHardwareBuffer_release(buffer: *const c_void);
}

const HARDWARE_BUFFER_IMAGE_CACHE_CAPACITY: usize = 16;

unsafe fn acquire_hardware_buffer(buffer: *const c_void) {
    #[cfg(target_os = "android")]
    unsafe {
        AHardwareBuffer_acquire(buffer);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = buffer;
    }
}

unsafe fn release_hardware_buffer(buffer: *const c_void) {
    #[cfg(target_os = "android")]
    unsafe {
        AHardwareBuffer_release(buffer);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = buffer;
    }
}

struct CachedHardwareBufferEntry {
    buffer: usize,
    image: egl::EGLImage,
}

pub(crate) struct HardwareBufferImageCache {
    context: Rc<GraphicsContext>,
    capacity: usize,
    entries: VecDeque<CachedHardwareBufferEntry>,
    bound_buffer: Option<usize>,
}

impl HardwareBufferImageCache {
    pub(crate) fn new(context: Rc<GraphicsContext>) -> Self {
        Self {
            context,
            capacity: HARDWARE_BUFFER_IMAGE_CACHE_CAPACITY,
            entries: VecDeque::with_capacity(HARDWARE_BUFFER_IMAGE_CACHE_CAPACITY),
            bound_buffer: None,
        }
    }

    pub(crate) unsafe fn bind_to_texture(
        &mut self,
        buffer: *const c_void,
        texture: gl::Texture,
    ) -> bool {
        if buffer.is_null() {
            return false;
        }

        let key = buffer as usize;
        if let Some(index) = self.entries.iter().position(|entry| entry.buffer == key) {
            let entry = self.entries.remove(index).unwrap();
            let image = entry.image;
            self.entries.push_back(entry);

            if self.bound_buffer != Some(key) {
                unsafe {
                    self.context
                        .bind_hardware_buffer_image_to_texture(image, texture);
                }
                self.bound_buffer = Some(key);
            }

            return true;
        }

        let Some(image) = (unsafe { self.context.create_hardware_buffer_image(buffer) }) else {
            return false;
        };
        unsafe { acquire_hardware_buffer(buffer) };

        if self.entries.len() >= self.capacity
            && let Some(evicted) = self.entries.pop_front()
        {
            if self.bound_buffer == Some(evicted.buffer) {
                self.bound_buffer = None;
            }
            unsafe {
                self.context.destroy_hardware_buffer_image(evicted.image);
                release_hardware_buffer(evicted.buffer as *const c_void);
            }
        }

        self.entries
            .push_back(CachedHardwareBufferEntry { buffer: key, image });
        unsafe {
            self.context
                .bind_hardware_buffer_image_to_texture(image, texture);
        }
        self.bound_buffer = Some(key);

        true
    }

    pub(crate) unsafe fn clear(&mut self) {
        self.bound_buffer = None;
        while let Some(entry) = self.entries.pop_front() {
            unsafe {
                self.context.destroy_hardware_buffer_image(entry.image);
                release_hardware_buffer(entry.buffer as *const c_void);
            }
        }
    }
}

impl Drop for HardwareBufferImageCache {
    fn drop(&mut self) {
        unsafe {
            self.clear();
        }
    }
}

type CreateImageFn = unsafe extern "C" fn(
    egl::EGLDisplay,
    egl::EGLContext,
    egl::Enum,
    egl::EGLClientBuffer,
    *const egl::Int,
) -> egl::EGLImage;
type DestroyImageFn = unsafe extern "C" fn(egl::EGLDisplay, egl::EGLImage) -> egl::Boolean;
type GetNativeClientBufferFn = unsafe extern "C" fn(*const c_void) -> egl::EGLClientBuffer;
type ImageTargetTexture2DFn = unsafe extern "C" fn(egl::Enum, egl::EGLImage);

pub struct HandData {
    pub grip_motion: Option<DeviceMotion>,
    pub detached_grip_motion: Option<DeviceMotion>,
    pub skeleton_joints: Option<[Pose; 26]>,
}

pub fn check_error(gl: &gl::Context, message_context: &str) {
    let err = unsafe { gl.get_error() };
    if err != glow::NO_ERROR {
        alvr_common::error!("gl error {message_context} -> {err}");
        std::process::abort();
    }
}

macro_rules! ck {
    ($gl_ctx:ident.$($gl_cmd:tt)*) => {{
        let res = $gl_ctx.$($gl_cmd)*;

        #[cfg(debug_assertions)]
        crate::check_error(&$gl_ctx, &format!("{}:{}: {}", file!(), line!(), stringify!($($gl_cmd)*)));

        res
    }};
}
pub(crate) use ck;

fn projection_from_fov(fov: Fov) -> Mat4 {
    const NEAR: f32 = 0.1;

    let tanl = f32::tan(fov.left);
    let tanr = f32::tan(fov.right);
    let tanu = f32::tan(fov.up);
    let tand = f32::tan(fov.down);
    let a = 2.0 / (tanr - tanl);
    let b = 2.0 / (tanu - tand);
    let c = (tanr + tanl) / (tanr - tanl);
    let d = (tanu + tand) / (tanu - tand);

    // note: for wgpu compatibility, the b and d components should be flipped. Maybe a bug in the
    // viewport handling in wgpu?
    Mat4::from_cols(
        Vec4::new(a, 0.0, c, 0.0),
        Vec4::new(0.0, -b, -d, 0.0),
        Vec4::new(0.0, 0.0, -1.0, -NEAR),
        Vec4::new(0.0, 0.0, -1.0, 0.0),
    )
    .transpose()
}

pub fn choose_swapchain_format(supported_formats: &[u32], enable_hdr: bool) -> u32 {
    // Priority-sorted list of swapchain formats we'll accept--
    let mut app_supported_swapchain_formats = vec![gl::SRGB8_ALPHA8, gl::RGBA8];

    // float16 is required for HDR output. However, float16 swapchains
    // have a high perf cost, so only use these if HDR is enabled.
    if enable_hdr {
        app_supported_swapchain_formats.insert(0, gl::RGBA16F);
    }

    for format in app_supported_swapchain_formats {
        if supported_formats.contains(&format) {
            return format;
        }
    }

    // If we can't enumerate, default to a required format
    gl::RGBA8
}

pub fn gl_format_to_wgpu(format: u32) -> TextureFormat {
    match format {
        gl::SRGB8_ALPHA8 => TextureFormat::Rgba8UnormSrgb,
        gl::RGBA8 => TextureFormat::Rgba8Unorm,
        gl::RGBA16F => TextureFormat::Rgba16Float,
        _ => panic!("Unsupported GL format: {format}"),
    }
}

pub fn create_texture(device: &Device, resolution: UVec2, format: TextureFormat) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: None,
        size: Extent3d {
            width: resolution.x,
            height: resolution.y,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn create_texture_from_gles(
    device: &Device,
    texture: u32,
    resolution: UVec2,
    format: TextureFormat,
) -> Texture {
    use std::num::NonZeroU32;
    use wgpu::{
        TextureUses,
        hal::{self, MemoryFlags, api},
    };

    let size = Extent3d {
        width: resolution.x,
        height: resolution.y,
        depth_or_array_layers: 1,
    };

    unsafe {
        let hal_device = device.as_hal::<hal::api::Gles>();
        let hal_texture = hal_device.unwrap().texture_from_raw(
            NonZeroU32::new(texture).unwrap(),
            &hal::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUses::COLOR_TARGET,
                memory_flags: MemoryFlags::empty(),
                view_formats: vec![],
            },
            Some(Box::new(|| ())),
        );

        device.create_texture_from_hal::<api::Gles>(
            hal_texture,
            &TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        )
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn create_texture_from_gles(_: &Device, _: u32, _: UVec2, _: TextureFormat) -> Texture {
    unimplemented!()
}

// This is used to convert OpenXR swapchains to wgpu
pub fn create_gl_swapchain(
    device: &Device,
    gl_textures: &[u32],
    resolution: UVec2,
    format: TextureFormat,
) -> Vec<TextureView> {
    gl_textures
        .iter()
        .map(|gl_tex| {
            create_texture_from_gles(device, *gl_tex, resolution, format)
                .create_view(&Default::default())
        })
        .collect()
}

pub struct GraphicsContext {
    _instance: Instance,

    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    adapter: wgpu::Adapter,

    device: Device,
    queue: Queue,
    pub egl_display: egl::Display,
    pub egl_config: egl::Config,
    pub egl_context: egl::Context,
    pub gl_context: gl::Context,

    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    dummy_surface: egl::Surface,

    create_image: CreateImageFn,
    destroy_image: DestroyImageFn,
    get_native_client_buffer: GetNativeClientBufferFn,
    image_target_texture_2d: ImageTargetTexture2DFn,
}

impl GraphicsContext {
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    pub fn new_gl() -> Self {
        use std::mem;
        use wgpu::{
            Backends, DeviceDescriptor, Features, InstanceDescriptor, InstanceFlags, Limits,
            MemoryHints, Trace, hal::api,
        };

        const CREATE_IMAGE_FN_STR: &str = "eglCreateImageKHR";
        const DESTROY_IMAGE_FN_STR: &str = "eglDestroyImageKHR";
        const GET_NATIVE_CLIENT_BUFFER_FN_STR: &str = "eglGetNativeClientBufferANDROID";
        const IMAGE_TARGET_TEXTURE_2D_FN_STR: &str = "glEGLImageTargetTexture2DOES";

        let flags = if cfg!(debug_assertions) {
            InstanceFlags::DEBUG | InstanceFlags::VALIDATION
        } else {
            InstanceFlags::empty()
        };

        let instance = Instance::new(InstanceDescriptor {
            backends: Backends::GL,
            flags,
            memory_budget_thresholds: Default::default(),
            backend_options: Default::default(),
            display: Default::default(),
        });

        let adapter = pollster::block_on(instance.enumerate_adapters(Backends::GL)).remove(0);
        let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
            label: None,
            required_features: Features::IMMEDIATES,
            required_limits: Limits {
                max_immediate_size: MAX_IMMEDIATE_SIZE,
                ..adapter.limits()
            },
            experimental_features: unsafe { wgpu::ExperimentalFeatures::enabled() }, // Vulkan Video, might need this???
            memory_hints: MemoryHints::Performance,
            trace: Trace::Off,
        }))
        .unwrap();

        let raw_instance = unsafe { instance.as_hal::<api::Gles>() }.unwrap();

        let egl_display = raw_instance.raw_display();
        let egl_config = raw_instance.egl_config();

        let (
            egl_context,
            gl_context,
            dummy_surface,
            create_image,
            destroy_image,
            get_native_client_buffer,
            image_target_texture_2d,
        ) = unsafe {
            let raw_adapter = adapter.as_hal::<api::Gles>().unwrap();
            let adapter_context = raw_adapter.adapter_context();
            let egl_instance = adapter_context.egl_instance().unwrap();

            let egl_context = egl::Context::from_ptr(adapter_context.raw_context());

            const PBUFFER_ATTRIBS: [i32; 5] = [egl::WIDTH, 16, egl::HEIGHT, 16, egl::NONE];
            let dummy_surface = egl_instance
                .create_pbuffer_surface(egl_display, egl_config, &PBUFFER_ATTRIBS)
                .unwrap();

            egl_instance
                .make_current(
                    egl_display,
                    Some(dummy_surface),
                    Some(dummy_surface),
                    Some(egl_context),
                )
                .unwrap();

            let gl_context = gl::Context::from_loader_function(|fn_name| {
                egl_instance
                    .get_proc_address(fn_name)
                    .map_or(ptr::null(), |f| f as *const c_void)
            });

            let get_fn_ptr = |fn_name| {
                egl_instance
                    .get_proc_address(fn_name)
                    .map_or(ptr::null(), |f| f as *const c_void)
            };

            let create_image: CreateImageFn = mem::transmute(get_fn_ptr(CREATE_IMAGE_FN_STR));
            let destroy_image: DestroyImageFn = mem::transmute(get_fn_ptr(DESTROY_IMAGE_FN_STR));
            let get_native_client_buffer: GetNativeClientBufferFn =
                mem::transmute(get_fn_ptr(GET_NATIVE_CLIENT_BUFFER_FN_STR));
            let image_target_texture_2d: ImageTargetTexture2DFn =
                mem::transmute(get_fn_ptr(IMAGE_TARGET_TEXTURE_2D_FN_STR));

            (
                egl_context,
                gl_context,
                dummy_surface,
                create_image,
                destroy_image,
                get_native_client_buffer,
                image_target_texture_2d,
            )
        };

        Self {
            _instance: instance,
            adapter,
            device,
            queue,
            egl_display,
            egl_config,
            egl_context,
            gl_context,
            dummy_surface,
            create_image,
            destroy_image,
            get_native_client_buffer,
            image_target_texture_2d,
        }
    }

    #[cfg(any(windows, target_os = "macos", target_os = "ios"))]
    pub fn new_gl() -> Self {
        unimplemented!()
    }

    pub fn make_current(&self) {
        #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
        unsafe {
            let raw_adapter = self.adapter.as_hal::<wgpu::hal::api::Gles>().unwrap();
            let egl_instance = raw_adapter.adapter_context().egl_instance().unwrap();

            egl_instance
                .make_current(
                    self.egl_display,
                    Some(self.dummy_surface),
                    Some(self.dummy_surface),
                    Some(self.egl_context),
                )
                .unwrap();
        };
    }

    /// # Safety
    /// `buffer` must be a valid AHardwareBuffer.
    pub(crate) unsafe fn create_hardware_buffer_image(
        &self,
        buffer: *const c_void,
    ) -> Option<egl::EGLImage> {
        const EGL_NATIVE_BUFFER_ANDROID: u32 = 0x3140;

        if buffer.is_null() {
            return None;
        }

        let client_buffer = unsafe { (self.get_native_client_buffer)(buffer) };
        if client_buffer.is_null() {
            alvr_common::warn!("eglGetNativeClientBufferANDROID returned null");
            return None;
        }

        let image = unsafe {
            (self.create_image)(
                self.egl_display.as_ptr(),
                egl::NO_CONTEXT,
                EGL_NATIVE_BUFFER_ANDROID,
                client_buffer,
                ptr::null(),
            )
        };
        if image.is_null() {
            alvr_common::warn!("eglCreateImageKHR returned EGL_NO_IMAGE");
            return None;
        }

        Some(image)
    }

    /// # Safety
    /// `image` must be a valid `EGLImageKHR` and `texture` a valid GL texture.
    pub(crate) unsafe fn bind_hardware_buffer_image_to_texture(
        &self,
        image: egl::EGLImage,
        texture: gl::Texture,
    ) {
        unsafe {
            self.gl_context
                .bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(texture));
        }
        #[cfg(debug_assertions)]
        check_error(&self.gl_context, "bind texture OES");

        unsafe { (self.image_target_texture_2d)(GL_TEXTURE_EXTERNAL_OES, image) };
        #[cfg(debug_assertions)]
        check_error(&self.gl_context, "image_target_texture_2d");
    }

    /// # Safety
    /// `image` must have been created by this graphics context.
    pub(crate) unsafe fn destroy_hardware_buffer_image(&self, image: egl::EGLImage) {
        let destroyed = unsafe { (self.destroy_image)(self.egl_display.as_ptr(), image) };
        if destroyed == egl::FALSE {
            alvr_common::warn!("eglDestroyImageKHR returned EGL_FALSE");
        }
    }

    /// # Safety
    /// `buffer` must be a valid AHardwareBuffer.
    /// `texture` must be a valid GL texture.
    pub unsafe fn render_ahardwarebuffer_using_texture(
        &self,
        buffer: *const c_void,
        texture: gl::Texture,
        render_cb: impl FnOnce(),
    ) {
        if let Some(image) = unsafe { self.create_hardware_buffer_image(buffer) } {
            unsafe { self.bind_hardware_buffer_image_to_texture(image, texture) };
            render_cb();
            unsafe { self.destroy_hardware_buffer_image(image) };
        }
    }
}

#[cfg(not(windows))]
impl Default for GraphicsContext {
    fn default() -> Self {
        Self::new_gl()
    }
}
