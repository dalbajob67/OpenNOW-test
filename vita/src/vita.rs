//! PlayStation Vita system calls used by the hardware decoder.
//!
//! The bindings come from `vitasdk-sys`, so the VPK links the same import stubs
//! as other Vita homebrew. Keeping the C layouts in that crate avoids a second,
//! subtly different copy of the AVCDEC ABI.
#![cfg(target_os = "vita")]

use std::ffi::{c_void, CString};

pub use vitasdk_sys::*;

/// A physically contiguous CDRAM allocation used for the decoder frame buffer.
/// `sceAvcdec` rejects buffers that are not physically contiguous.
pub struct CdramBlock {
    uid: SceUID,
    base: *mut c_void,
    size: usize,
}

impl CdramBlock {
    pub fn alloc(name: &str, size: usize) -> Result<Self, i32> {
        let cname = CString::new(name).map_err(|_| -1)?;
        let size = size.max(1);
        let uid = unsafe {
            sceKernelAllocMemBlock(
                cname.as_ptr(),
                SCE_KERNEL_MEMBLOCK_TYPE_USER_CDRAM_RW,
                size as SceSize,
                std::ptr::null_mut(),
            )
        };
        if uid < 0 {
            return Err(uid);
        }
        let mut base: *mut c_void = std::ptr::null_mut();
        let result = unsafe { sceKernelGetMemBlockBase(uid, &mut base) };
        if result < 0 {
            unsafe { sceKernelFreeMemBlock(uid) };
            return Err(result);
        }
        Ok(Self { uid, base, size })
    }

    pub fn base(&self) -> *mut c_void {
        self.base
    }

    pub fn size(&self) -> usize {
        self.size
    }
}

impl Drop for CdramBlock {
    fn drop(&mut self) {
        unsafe { sceKernelFreeMemBlock(self.uid) };
    }
}

/// Loads the AVCDec module. Some firmware reports an already-resident module
/// as a negative status; that is not a reason to abandon an otherwise usable
/// decoder.
pub fn load_avcdec_module() -> bool {
    let result = unsafe { sceSysmoduleLoadModule(SCE_SYSMODULE_AVCDEC) };
    result >= 0 || matches!(result as u32, 0x805a_1000 | 0xc05a_1000)
}
