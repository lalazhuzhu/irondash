/// Android HardwareBuffer Payload Support
/// 
/// 这是对 irondash_texture 的扩展，支持直接使用 AHardwareBuffer
/// 实现真正的零拷贝纹理渲染

use std::ffi::c_void;
use std::sync::Arc;

use crate::PayloadProvider;

/// 原生 HardwareBuffer 句柄包装
/// 
/// 这个结构体封装了 AHardwareBuffer* 指针
/// 并实现了正确的引用计数管理
#[derive(Debug, Clone)]
pub struct NativeHardwareBuffer {
    pub buffer_ptr: *mut c_void, // AHardwareBuffer*
    // 可选：持有 Java 侧 GlobalRef（如果从 Java 层分配）
    // pub java_ref: Option<jni::objects::GlobalRef>,
}

unsafe impl Send for NativeHardwareBuffer {}
unsafe impl Sync for NativeHardwareBuffer {}

impl NativeHardwareBuffer {
    /// 从原始指针创建
    pub fn from_ptr(buffer_ptr: *mut c_void) -> Self {
        if !buffer_ptr.is_null() {
            unsafe {
                ndk_sys::AHardwareBuffer_acquire(buffer_ptr);
            }
        }
        Self { buffer_ptr }
    }
    
    /// 检查是否有效
    pub fn is_valid(&self) -> bool {
        !self.buffer_ptr.is_null()
    }
    
    /// 获取原始指针
    pub fn as_ptr(&self) -> *mut c_void {
        self.buffer_ptr
    }
}

impl Drop for NativeHardwareBuffer {
    fn drop(&mut self) {
        if !self.buffer_ptr.is_null() {
            unsafe {
                ndk_sys::AHardwareBuffer_release(self.buffer_ptr);
            }
        }
    }
}

// 必须实现 Send/Sync 以便在线程间传递
unsafe impl Send for NativeHardwareBuffer {}
unsafe impl Sync for NativeHardwareBuffer {}

/// HardwareBuffer Provider Trait
pub trait HardwareBufferProvider: Send + Sync {
    fn get(&self) -> NativeHardwareBuffer;
}

/// Boxed HardwareBuffer Provider
pub type BoxedHardwareBuffer = Box<dyn HardwareBufferProvider + Send + Sync>;

/// 简单的 HardwareBuffer Provider 实现
pub struct SimpleHardwareBufferProvider {
    buffer: NativeHardwareBuffer,
}

impl SimpleHardwareBufferProvider {
    pub fn new(buffer_ptr: *mut c_void) -> Self {
        Self {
            buffer: NativeHardwareBuffer::from_ptr(buffer_ptr),
        }
    }
}

impl HardwareBufferProvider for SimpleHardwareBufferProvider {
    fn get(&self) -> NativeHardwareBuffer {
        self.buffer.clone()
    }
}

impl PayloadProvider<BoxedHardwareBuffer> for SimpleHardwareBufferProvider {
    fn get_payload(&self) -> BoxedHardwareBuffer {
        Box::new(SimpleHardwareBufferProvider::new(self.buffer.as_ptr()))
    }
}
