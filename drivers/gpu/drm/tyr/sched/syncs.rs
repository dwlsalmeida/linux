// SPDX-License-Identifier: GPL-2.0 or MIT

/// Minimal 64-bit firmware sync object layout.
///
/// Groups allocate one of these per queue so later submit and event handling
/// changes have stable storage for firmware completion state.
use kernel::{
    drm::gem::BaseObject,
    io::Io,
    prelude::*,
};

use crate::gem;

#[repr(C)]
pub(crate) struct SyncObj64b {
    pub(crate) seqno: u64,
    pub(crate) status: u32,
    pub(crate) pad: u32,
}

impl SyncObj64b {
    #[expect(dead_code)]
    pub(super) fn read(mem: &gem::MappedBo, offset: usize) -> Result<Self> {
        let end = offset
            .checked_add(core::mem::size_of::<Self>())
            .ok_or(EINVAL)?;

        if end > mem.size() {
            return Err(EINVAL);
        }

        let vmap = mem.vmap();
        // SAFETY: `offset..end` was bounds-checked against the mapped object size,
        // so the computed pointer is valid for a single `SyncObj64b` read.
        let ptr = unsafe { (vmap.addr() as *mut u8).add(offset).cast::<Self>() };

        // SAFETY: `ptr` points into the mapped sync object storage and is valid for
        // a volatile read of one `SyncObj64b` value.
        Ok(unsafe { core::ptr::read_volatile(ptr) })
    }

    pub(super) fn write(mem: &gem::MappedBo, offset: usize, value: Self) -> Result {
        let end = offset
            .checked_add(core::mem::size_of::<Self>())
            .ok_or(EINVAL)?;

        if end > mem.size() {
            return Err(EINVAL);
        }

        let vmap = mem.vmap();
        // SAFETY: `offset..end` was bounds-checked against the mapped object size,
        // so the computed pointer is valid for a single `SyncObj64b` write.
        let ptr = unsafe { (vmap.addr() as *mut u8).add(offset).cast::<Self>() };

        // SAFETY: `ptr` points into the mapped sync object storage and is valid for
        // a volatile write of one `SyncObj64b` value.
        unsafe { core::ptr::write_volatile(ptr, value) };

        Ok(())
    }
}