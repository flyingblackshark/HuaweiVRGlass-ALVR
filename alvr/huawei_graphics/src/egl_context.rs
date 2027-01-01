use crate::{GL_TEXTURE_EXTERNAL_OES, check_error};
use glow::{self as gl, HasContext};
use khronos_egl as egl;
use std::{collections::VecDeque, ffi::c_void, mem, ptr, rc::Rc};

#[cfg(target_os = "android")]
#[link(name = "android")]
unsafe extern "C" {
    fn AHardwareBuffer_acquire(buffer: *const c_void);
    fn AHardwareBuffer_release(buffer: *const c_void);
}

#[cfg(target_os = "android")]
#[link(name = "EGL")]
unsafe extern "C" {
    fn eglGetCurrentContext() -> egl::EGLContext;
    fn eglGetCurrentDisplay() -> egl::EGLDisplay;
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

const HARDWARE_BUFFER_IMAGE_CACHE_CAPACITY: usize = 16;

struct CachedHardwareBufferEntry {
    buffer: usize,
    image: egl::EGLImage,
}

pub(crate) struct HardwareBufferImageCache {
    context: Rc<HuaweiEglContext>,
    capacity: usize,
    entries: VecDeque<CachedHardwareBufferEntry>,
    bound_buffer: Option<usize>,
}

impl HardwareBufferImageCache {
    pub(crate) fn new(context: Rc<HuaweiEglContext>) -> Self {
        Self {
            context,
            capacity: HARDWARE_BUFFER_IMAGE_CACHE_CAPACITY,
            entries: VecDeque::with_capacity(HARDWARE_BUFFER_IMAGE_CACHE_CAPACITY),
            bound_buffer: None,
        }
    }

    pub(crate) fn is_bound(&self, buffer: *const c_void) -> bool {
        !buffer.is_null() && self.bound_buffer == Some(buffer as usize)
    }

    /// # Safety
    /// `buffer` must be null or point to a valid `AHardwareBuffer`.
    /// `texture` must be a valid GL texture in the current EGL context.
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
        unsafe { AHardwareBuffer_acquire(buffer) };

        if self.entries.len() >= self.capacity
            && let Some(evicted) = self.entries.pop_front()
        {
            if self.bound_buffer == Some(evicted.buffer) {
                self.bound_buffer = None;
            }
            unsafe {
                self.context.destroy_hardware_buffer_image(evicted.image);
                AHardwareBuffer_release(evicted.buffer as *const c_void);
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

    /// # Safety
    /// Safe to call without a current EGL context because `eglDestroyImageKHR` only requires display.
    pub(crate) unsafe fn clear(&mut self) {
        self.bound_buffer = None;
        while let Some(entry) = self.entries.pop_front() {
            unsafe {
                self.context.destroy_hardware_buffer_image(entry.image);
                AHardwareBuffer_release(entry.buffer as *const c_void);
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

/// Direct EGL 1.4 + GLES 3 context matching Huawei HVRSDK 3.5.x's `egl_environment.cpp`.
///
/// Uses `khronos-egl` and `glow` directly so Huawei VR Glass rendering never depends on `wgpu-hal`.
pub struct HuaweiEglContext {
    egl: egl::DynamicInstance<egl::EGL1_4>,
    pub display: egl::Display,
    pub config: egl::Config,
    pub context: egl::Context,
    pub surface: egl::Surface,
    pub gl_context: gl::Context,
    create_image: CreateImageFn,
    destroy_image: DestroyImageFn,
    get_native_client_buffer: GetNativeClientBufferFn,
    image_target_texture_2d: ImageTargetTexture2DFn,
}

impl HuaweiEglContext {
    pub fn new(native_window: *mut c_void) -> Self {
        let egl = unsafe {
            egl::DynamicInstance::<egl::EGL1_4>::load_required()
                .expect("failed to load the Android EGL 1.4 API")
        };
        let display = unsafe { egl.get_display(egl::DEFAULT_DISPLAY) }
            .expect("failed to acquire the default EGL display");
        egl.initialize(display)
            .expect("failed to initialize the default EGL display");

        let mut configs = Vec::with_capacity(
            egl.get_config_count(display)
                .expect("failed to query EGL config count"),
        );
        egl.get_configs(display, &mut configs)
            .expect("failed to enumerate EGL configs");

        // Match Huawei's egl_environment.cpp: first GLES 3 config that supports both window and
        // pbuffer surfaces, with RGB8, depth24 and no multisampling.
        let config = configs
            .into_iter()
            .find(|&config| {
                let attr = |name| egl.get_config_attrib(display, config, name).unwrap_or(-1);
                attr(egl::RENDERABLE_TYPE) & egl::OPENGL_ES3_BIT == egl::OPENGL_ES3_BIT
                    && attr(egl::SURFACE_TYPE) & (egl::WINDOW_BIT | egl::PBUFFER_BIT)
                        == egl::WINDOW_BIT | egl::PBUFFER_BIT
                    && attr(egl::RED_SIZE) == 8
                    && attr(egl::GREEN_SIZE) == 8
                    && attr(egl::BLUE_SIZE) == 8
                    && attr(egl::DEPTH_SIZE) == 24
                    && attr(egl::SAMPLES) == 0
            })
            .expect("Huawei-compatible EGL config not found");

        let context_attributes = [egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE];
        let context = egl
            .create_context(display, config, None, &context_attributes)
            .expect("failed to create Huawei GLES 3 context");
        let surface = unsafe {
            egl.create_window_surface(display, config, native_window.cast(), None)
                .expect("failed to create Huawei EGL window surface")
        };
        egl.make_current(display, Some(surface), Some(surface), Some(context))
            .expect("failed to make Huawei EGL context current");

        let gl_context = unsafe {
            gl::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(ptr::null(), |func| func as *const c_void)
            })
        };

        let load_ext = |name: &str| {
            egl.get_proc_address(name)
                .unwrap_or_else(|| panic!("missing required EGL/GLES extension: {name}"))
        };

        let create_image: CreateImageFn = unsafe { mem::transmute(load_ext("eglCreateImageKHR")) };
        let destroy_image: DestroyImageFn =
            unsafe { mem::transmute(load_ext("eglDestroyImageKHR")) };
        let get_native_client_buffer: GetNativeClientBufferFn =
            unsafe { mem::transmute(load_ext("eglGetNativeClientBufferANDROID")) };
        let image_target_texture_2d: ImageTargetTexture2DFn =
            unsafe { mem::transmute(load_ext("glEGLImageTargetTexture2DOES")) };

        Self {
            egl,
            display,
            config,
            context,
            surface,
            gl_context,
            create_image,
            destroy_image,
            get_native_client_buffer,
            image_target_texture_2d,
        }
    }

    pub fn make_current(&self) {
        self.egl
            .make_current(
                self.display,
                Some(self.surface),
                Some(self.surface),
                Some(self.context),
            )
            .expect("failed to restore Huawei EGL context");
    }

    pub fn has_current_egl_context(&self) -> bool {
        unsafe {
            let current_context = eglGetCurrentContext();
            let current_display = eglGetCurrentDisplay();
            !current_context.is_null()
                && current_context == self.context.as_ptr()
                && current_display == self.display.as_ptr()
        }
    }

    pub fn get_proc_address(&self, name: &str) -> *const c_void {
        self.egl
            .get_proc_address(name)
            .map_or(ptr::null(), |function| function as *const c_void)
    }

    /// # Safety
    /// `buffer` must be a valid `AHardwareBuffer` pointer.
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
                self.display.as_ptr(),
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
    /// `image` must be a valid `EGLImageKHR` and `texture` a valid GL texture in current context.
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
    /// `image` must have been created by this context.
    pub(crate) unsafe fn destroy_hardware_buffer_image(&self, image: egl::EGLImage) {
        let destroyed = unsafe { (self.destroy_image)(self.display.as_ptr(), image) };
        if destroyed == egl::FALSE {
            alvr_common::warn!("eglDestroyImageKHR returned EGL_FALSE");
        }
    }
}

impl Drop for HuaweiEglContext {
    fn drop(&mut self) {
        if self.has_current_egl_context() {
            let _ = self.egl.make_current(self.display, None, None, None);
        }
        let _ = self.egl.destroy_surface(self.display, self.surface);
        let _ = self.egl.destroy_context(self.display, self.context);
    }
}
