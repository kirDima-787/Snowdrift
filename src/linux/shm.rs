//! Anonymous shared-memory buffer backed by `memfd_create` + `mmap`.

use std::ffi::CStr;
use std::os::unix::io::{AsFd, BorrowedFd, OwnedFd};
use std::ptr::NonNull;

use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};

pub struct ShmBuffer {
    fd: OwnedFd,
    ptr: NonNull<u8>,
    len: usize,
}

impl ShmBuffer {
    pub fn new(name: &CStr, len: usize) -> Result<Self, String> {
        let alloc_len = len.max(4);
        let fd = memfd_create(name, MemfdFlags::CLOEXEC).map_err(|e| format!("memfd_create failed: {e}"))?;
        ftruncate(&fd, alloc_len as u64).map_err(|e| format!("ftruncate failed: {e}"))?;
        let raw = unsafe {
            mmap(std::ptr::null_mut(), alloc_len, ProtFlags::READ | ProtFlags::WRITE, MapFlags::SHARED, &fd, 0)
                .map_err(|e| format!("mmap failed: {e}"))?
        };
        let ptr = NonNull::new(raw.cast::<u8>()).ok_or_else(|| "mmap returned null".to_string())?;
        Ok(Self { fd, ptr, len: alloc_len })
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn try_clone_fd(&self) -> std::io::Result<OwnedFd> {
        self.fd.try_clone()
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        unsafe {
            let _ = munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}
