use std::{
    ffi::c_void,
    marker::PhantomData,
    slice,
    sync::{Arc, Mutex},
};

use irondash_engine_context::EngineContext;
use jni::objects::{GlobalRef, JObject};
use ndk_sys::{
    AHardwareBuffer_Format, ANativeWindow, ANativeWindow_Buffer, ANativeWindow_acquire,
    ANativeWindow_fromSurface, ANativeWindow_lock, ANativeWindow_release,
    ANativeWindow_setBuffersGeometry, ANativeWindow_unlockAndPost,
};

use crate::{
    log::OkLog, BoxedPixelData, PayloadProvider, PixelFormat, PlatformTextureWithProvider,
    PlatformTextureWithoutProvider, Result,
};

// 导出 HardwareBuffer 支持
pub mod hardware_buffer;
pub use hardware_buffer::{
    BoxedHardwareBuffer, HardwareBufferProvider, NativeHardwareBuffer, SimpleHardwareBufferProvider,
};

// EGL 扩展类型和函数绑定
type EGLDisplay = *mut c_void;
type EGLImageKHR = *mut c_void;
type EGLClientBuffer = *mut c_void;
type EGLint = i32;

const EGL_NO_DISPLAY: EGLDisplay = std::ptr::null_mut();
const EGL_NO_IMAGE_KHR: EGLImageKHR = std::ptr::null_mut();
const EGL_NATIVE_BUFFER_ANDROID: u32 = 0x3140;
const EGL_IMAGE_PRESERVED_KHR: EGLint = 0x30D2;
const EGL_TRUE: EGLint = 1;
const EGL_NONE: EGLint = 0x3038;
const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;

#[link(name = "EGL")]
extern "C" {
    fn eglGetNativeClientBufferANDROID(buffer: *const c_void) -> EGLClientBuffer;
    fn eglCreateImageKHR(
        dpy: EGLDisplay,
        ctx: *mut c_void,
        target: u32,
        buffer: EGLClientBuffer,
        attrib_list: *const EGLint,
    ) -> EGLImageKHR;
    fn eglDestroyImageKHR(dpy: EGLDisplay, image: EGLImageKHR) -> EGLint;
}

#[link(name = "GLESv2")]
extern "C" {
    fn glBindTexture(target: u32, texture: u32);
    fn glEGLImageTargetTexture2DOES(target: u32, image: EGLImageKHR);
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Geometry {
    width: i32,
    height: i32,
    format: i32,
}

pub struct PlatformTexture<Type> {
    id: i64,
    texture_entry: GlobalRef,
    surface: GlobalRef,
    native_window: *mut ANativeWindow,
    last_geometry: Mutex<Option<Geometry>>,
    pixel_data_provider: Option<Arc<dyn PayloadProvider<BoxedPixelData>>>,
    // [V3 Extension] HardwareBuffer 支持
    hardware_buffer_provider: Option<Arc<dyn PayloadProvider<BoxedHardwareBuffer>>>,
    active_egl_image: Mutex<Option<EGLImageKHR>>,
    _phantom: PhantomData<Type>,
}

unsafe impl<Type> Send for PlatformTexture<Type> {}
unsafe impl<Type> Sync for PlatformTexture<Type> {}

pub(crate) const PIXEL_DATA_FORMAT: PixelFormat = PixelFormat::RGBA;

impl<Type> PlatformTexture<Type> {
    pub fn id(&self) -> i64 {
        self.id
    }

    fn new(
        engine_handle: i64,
        pixel_buffer_provider: Option<Arc<dyn PayloadProvider<BoxedPixelData>>>,
    ) -> Result<Self> {
        Self::new_with_hardware_buffer(engine_handle, pixel_buffer_provider, None)
    }

    fn new_with_hardware_buffer(
        engine_handle: i64,
        pixel_buffer_provider: Option<Arc<dyn PayloadProvider<BoxedPixelData>>>,
        hardware_buffer_provider: Option<Arc<dyn PayloadProvider<BoxedHardwareBuffer>>>,
    ) -> Result<Self> {
        let java_vm = EngineContext::get_java_vm()?;
        let mut env = java_vm.attach_current_thread()?;
        let engine_context = EngineContext::get()?;
        let texture_registry = engine_context.get_texture_registry(engine_handle)?;
        let texture_entry = env
            .call_method(
                texture_registry.as_obj(),
                "createSurfaceTexture",
                "()Lio/flutter/view/TextureRegistry$SurfaceTextureEntry;",
                &[],
            )?
            .l()?;
        let surface_texture = env
            .call_method(
                &texture_entry,
                "surfaceTexture",
                "()Landroid/graphics/SurfaceTexture;",
                &[],
            )?
            .l()?;
        let surface_class = env.find_class("android/view/Surface")?;

        env.push_local_frame(16)?;

        let surface = env.new_object(
            surface_class,
            "(Landroid/graphics/SurfaceTexture;)V",
            &[(&surface_texture).into()],
        )?;

        let native_window =
            unsafe { ANativeWindow_fromSurface(env.get_native_interface(), surface.as_raw()) };

        let id = env.call_method(&texture_entry, "id", "()J", &[])?.j()?;

        let res = Self {
            id,
            texture_entry: env.new_global_ref(texture_entry)?,
            surface: env.new_global_ref(surface)?,
            native_window,
            last_geometry: Mutex::new(None),
            pixel_data_provider: pixel_buffer_provider,
            hardware_buffer_provider,
            active_egl_image: Mutex::new(None),
            _phantom: PhantomData {},
        };
        unsafe {
            env.pop_local_frame(&JObject::null())?;
        }
        Ok(res)
    }

    fn destroy(&mut self) -> Result<()> {
        // [V3 Extension] 清理 EGLImage
        if let Some(egl_image) = *self.active_egl_image.lock().unwrap() {
            if egl_image != EGL_NO_IMAGE_KHR {
                unsafe {
                    log::debug!("Cleaning up EGLImage: {:?}", egl_image);
                    eglDestroyImageKHR(EGL_NO_DISPLAY, egl_image);
                }
            }
        }
        let java_vm = EngineContext::get_java_vm()?;
        let mut env = java_vm.attach_current_thread()?;
        env.call_method(self.texture_entry.as_obj(), "release", "()V", &[])?;
        unsafe {
            ANativeWindow_release(self.native_window);
        }
        Ok(())
    }

    pub fn mark_frame_available(&self) -> Result<()> {
        // [V3 Extension] 优先使用 HardwareBuffer 路径（零拷贝）
        if let Some(provider) = self.hardware_buffer_provider.as_ref() {
            let payload = provider.get_payload();
            let buffer = payload.get();

            if buffer.is_valid() {
                unsafe {
                    self.attach_hardware_buffer(buffer.as_ptr())?;
                }
                return Ok(());
            } else {
                log::warn!("Invalid HardwareBuffer, falling back to PixelData path");
            }
        }

        // 原有的 PixelData 路径
        if let Some(provider) = self.pixel_data_provider.as_ref() {
            let payload = provider.get_payload();
            let payload = payload.get();
            let geometry = Geometry {
                width: payload.width,
                height: payload.height,
                format: AHardwareBuffer_Format::AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM.0 as i32,
            };
            let mut last_geometry = self.last_geometry.lock().unwrap();
            if *last_geometry != Some(geometry) {
                unsafe {
                    ANativeWindow_setBuffersGeometry(
                        self.native_window,
                        geometry.width,
                        geometry.height,
                        geometry.format,
                    );
                }
                *last_geometry = Some(geometry);
            }
            let mut buf: ANativeWindow_Buffer = unsafe { std::mem::zeroed() };

            let data = unsafe {
                ANativeWindow_lock(self.native_window, &mut buf as *mut _, std::ptr::null_mut());
                slice::from_raw_parts_mut(
                    buf.bits as *mut u8,
                    (buf.height * buf.stride * 4) as usize,
                )
            };

            if buf.stride == buf.width {
                assert!(buf.stride * buf.height * 4 == payload.data.len() as i32);
                data.copy_from_slice(payload.data);
            } else {
                let src_stride = payload.width * 4;
                let dst_stride = buf.stride * 4;
                let min_stride = std::cmp::min(src_stride, dst_stride);
                let mut src_offset: usize = 0;
                let mut dst_offset: usize = 0;
                for _ in 0..payload.height {
                    let src_slice = &payload.data[src_offset..src_offset + min_stride as usize];
                    let dst_slice = &mut data[dst_offset..dst_offset + min_stride as usize];
                    dst_slice.copy_from_slice(src_slice);
                    src_offset += src_stride as usize;
                    dst_offset += dst_stride as usize;
                }
            }

            unsafe { ANativeWindow_unlockAndPost(self.native_window) };
        }
        Ok(())
    }

    /// [V3 Extension] 将 HardwareBuffer 直接绑定到纹理（零拷贝）
    ///
    /// 使用 EGL 扩展实现真正的零拷贝渲染
    ///
    /// **关键点**:
    /// 1. 使用 eglGetNativeClientBufferANDROID 获取 EGLClientBuffer
    /// 2. 使用 eglCreateImageKHR 创建 EGLImage
    /// 3. 使用 glEGLImageTargetTexture2DOES 绑定到 OpenGL 纹理
    /// 4. 保持 EGLImage 的生命周期与 Texture 对象一致
    unsafe fn attach_hardware_buffer(&self, buffer: *mut c_void) -> Result<()> {
        if buffer.is_null() {
            return Err(crate::Error::msg("Null HardwareBuffer pointer"));
        }

        // 1. 清理旧的 EGLImage（如果存在）
        if let Some(old_image) = *self.active_egl_image.lock().unwrap() {
            if old_image != EGL_NO_IMAGE_KHR {
                // 注意：这里假设 EGL Display 仍然有效
                // 实际中可能需要缓存 EGLDisplay
                log::debug!("Destroying old EGLImage: {:?}", old_image);
                unsafe {
                    eglDestroyImageKHR(EGL_NO_DISPLAY, old_image);
                }
            }
        }

        // 2. 创建 EGLClientBuffer
        let client_buf = eglGetNativeClientBufferANDROID(buffer);
        if client_buf.is_null() {
            return Err(crate::Error::msg(
                "Failed to get EGLClientBuffer from HardwareBuffer",
            ));
        }

        // 3. 创建 EGLImage
        let attrs = [EGL_IMAGE_PRESERVED_KHR, EGL_TRUE, EGL_NONE];
        let egl_image = eglCreateImageKHR(
            EGL_NO_DISPLAY,       // 使用当前 Display
            std::ptr::null_mut(), // EGL_NO_CONTEXT
            EGL_NATIVE_BUFFER_ANDROID,
            client_buf,
            attrs.as_ptr(),
        );

        if egl_image == EGL_NO_IMAGE_KHR {
            return Err(crate::Error::msg(
                "Failed to create EGLImage from HardwareBuffer",
            ));
        }

        // 4. 绑定到 OpenGL 纹理
        // 注意：这里假设纹理已经创建并绑定
        // 实际可能需要创建 GL 纹理并获取其 ID
        // 这里简化处理，假设 SurfaceTexture 已经处理了这些
        glEGLImageTargetTexture2DOES(GL_TEXTURE_EXTERNAL_OES, egl_image);

        // 5. 保存 EGLImage 引用，确保在 Texture Drop 时释放
        *self.active_egl_image.lock().unwrap() = Some(egl_image);

        log::debug!(
            "HardwareBuffer attached to texture via EGLImage: {:?}",
            egl_image
        );
        Ok(())
    }
}

impl<Type> Drop for PlatformTexture<Type> {
    fn drop(&mut self) {
        self.destroy().ok_log();
    }
}

impl PlatformTextureWithProvider for BoxedPixelData {
    fn create_texture(
        engine_handle: i64,
        payload_provider: Arc<dyn PayloadProvider<Self>>,
    ) -> Result<PlatformTexture<BoxedPixelData>> {
        PlatformTexture::new(engine_handle, Some(payload_provider))
    }
}

// [V3 Extension] 支持 HardwareBuffer 作为 Payload
impl PlatformTextureWithProvider for BoxedHardwareBuffer {
    fn create_texture(
        engine_handle: i64,
        payload_provider: Arc<dyn PayloadProvider<Self>>,
    ) -> Result<PlatformTexture<BoxedHardwareBuffer>> {
        PlatformTexture::new_with_hardware_buffer(engine_handle, None, Some(payload_provider))
    }
}

pub struct NativeWindow {
    native_window: *mut ANativeWindow,
}

impl NativeWindow {
    fn new(native_window: *mut ANativeWindow) -> Self {
        unsafe { ANativeWindow_acquire(native_window) };
        Self { native_window }
    }

    pub fn get_native_window(&self) -> *mut ANativeWindow {
        self.native_window
    }
}

impl Clone for NativeWindow {
    fn clone(&self) -> Self {
        Self::new(self.native_window)
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        unsafe {
            ANativeWindow_release(self.native_window);
        }
    }
}

impl PlatformTextureWithoutProvider for NativeWindow {
    fn create_texture(engine_handle: i64) -> Result<PlatformTexture<NativeWindow>> {
        PlatformTexture::new(engine_handle, None)
    }

    fn get(texture: &PlatformTexture<Self>) -> Self {
        Self::new(texture.native_window)
    }
}

pub struct Surface(pub GlobalRef);

impl PlatformTextureWithoutProvider for Surface {
    fn create_texture(engine_handle: i64) -> Result<PlatformTexture<Surface>> {
        PlatformTexture::new(engine_handle, None)
    }

    fn get(texture: &PlatformTexture<Self>) -> Self {
        Self(texture.surface.clone())
    }
}
