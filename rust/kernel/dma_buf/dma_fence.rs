// SPDX-License-Identifier: GPL-2.0
//
// Copyright (C) 2025, 2026 Red Hat Inc.:
//   - Philipp Stanner <pstanner@redhat.com>

//! DMA fence abstraction.
//!
//! This module provides safe Rust abstractions for the kernel's DMA fence
//! synchronization primitive (`struct dma_fence`).
//!
//! C header: [`include/linux/dma-fence.h`](srctree/include/linux/dma-fence.h)

use core::ptr::NonNull;

use crate::{
    bindings,
    error::{
        to_result,
        Result, //
    },
    prelude::*,
    sync::aref::{
        ARef,
        AlwaysRefCounted, //
    },
    time::Jiffies,
    types::Opaque,
};

/// The return type of [`PublicDmaFence::wait_timeout`].
#[derive(Debug, PartialEq, Eq)]
pub enum FenceWaitResult {
    /// The fence was signaled before the timeout elapsed.
    Signaled,
    /// The timeout elapsed before the fence was signaled.
    TimedOut,
}

/// A public DMA fence reference.
///
/// This is a reference-counted handle to a `dma_fence` that can be shared with
/// userspace and other kernel subsystems. It provides read-only access to fence
/// state ([`is_signaled`](Self::is_signaled), [`error`](Self::error),
/// [`wait`](Self::wait)) but intentionally does not allow signaling or setting
/// errors.
///
/// Only [`DriverDmaFence<T, Published>`] can signal fences.
///
/// # Invariants
///
/// The contained `Opaque<bindings::dma_fence>` refers to a valid, initialized
/// `dma_fence` that is always reference-counted.
#[repr(transparent)]
#[pin_data]
pub struct PublicDmaFence {
    #[pin]
    inner: Opaque<bindings::dma_fence>,
}

// SAFETY: DMA fences are designed to be shared across threads.
unsafe impl Send for PublicDmaFence {}
// SAFETY: DMA fences are designed to be shared across threads.
unsafe impl Sync for PublicDmaFence {}

// SAFETY: We correctly implement inc_ref/dec_ref via dma_fence_get/put, which
// keep the underlying dma_fence alive as long as any reference exists.
unsafe impl AlwaysRefCounted for PublicDmaFence {
    fn inc_ref(&self) {
        // SAFETY: `self.inner.get()` is a pointer to a valid `struct dma_fence`.
        unsafe { bindings::dma_fence_get(self.inner.get()) };
    }

    unsafe fn dec_ref(obj: NonNull<Self>) {
        // SAFETY: `obj` is never a NULL pointer; and when `dec_ref()` is called
        // the fence is by definition still valid and has a non-zero refcnt.
        unsafe {
            let raw_fence = (*obj.as_ptr()).inner.get();
            bindings::dma_fence_put(raw_fence);
        }
    }
}

impl From<*mut bindings::dma_fence> for ARef<PublicDmaFence> {
    fn from(value: *mut bindings::dma_fence) -> Self {
        // SAFETY: `value` is a pointer to a valid `struct dma_fence` with a
        // non-zero refcnt. Since `PublicDmaFence` is `repr(transparent)` over
        // `Opaque<dma_fence>`, the cast is sound.
        unsafe { ARef::from(&*value.cast_const().cast::<PublicDmaFence>()) }
    }
}

impl PublicDmaFence {
    /// Create an [`ARef<PublicDmaFence>`] from a raw pointer, taking ownership
    /// of one reference.
    ///
    /// # Safety
    ///
    /// `ptr` must be a valid, non-null pointer to a `dma_fence` and the caller
    /// must own a reference that is transferred to the returned [`ARef`].
    pub unsafe fn from_raw(ptr: *mut bindings::dma_fence) -> ARef<Self> {
        // SAFETY: ptr is valid and non-null per contract; repr(transparent)
        // guarantees the cast is sound.
        unsafe { ARef::from_raw(NonNull::new_unchecked(ptr.cast())) }
    }

    /// Create an [`ARef<PublicDmaFence>`] from a raw pointer, incrementing the
    /// refcount.
    ///
    /// # Safety
    ///
    /// `ptr` must be a valid, non-null pointer to a `dma_fence`.
    pub unsafe fn get_raw(ptr: *mut bindings::dma_fence) -> ARef<Self> {
        // SAFETY: The pointer is valid per the safety contract.
        unsafe { bindings::dma_fence_get(ptr) };
        // SAFETY: We just incremented the refcount.
        unsafe { Self::from_raw(ptr) }
    }

    /// Returns the raw `struct dma_fence` pointer.
    pub fn raw(&self) -> *mut bindings::dma_fence {
        self.inner.get()
    }

    /// Check if the fence has been signaled.
    pub fn is_signaled(&self) -> bool {
        // SAFETY: The pointer is valid per the type invariant.
        unsafe { bindings::dma_fence_is_signaled(self.inner.get()) }
    }

    /// Get the error from the fence, if any.
    ///
    /// Returns `Ok(())` if no error has been set, or the error that was set
    /// before signaling.
    pub fn error(&self) -> Result {
        // SAFETY: The pointer is valid per the type invariant.
        let err = unsafe { (*self.inner.get()).error };
        if err == 0 {
            Ok(())
        } else {
            Err(Error::from_errno(err))
        }
    }

    /// Wait for the fence to be signaled, blocking indefinitely.
    ///
    /// Returns an error if the wait was interrupted or another error occurred.
    pub fn wait(&self) -> Result {
        // SAFETY: The pointer is valid. We pass `false` for non-interruptible
        // wait and `isize::MAX` (MAX_SCHEDULE_TIMEOUT) to wait indefinitely.
        let ret = unsafe { bindings::dma_fence_wait_timeout(self.inner.get(), false, isize::MAX) };
        // CAST: `dma_fence_wait_timeout` returns a negative errno on failure,
        // which always fits in `c_int`. On success it returns the remaining
        // timeout (>= 0).
        to_result(ret as i32)
    }

    /// Wait for the fence to be signaled, with a timeout.
    ///
    /// Returns `Ok(FenceWaitResult::Signaled)` if the fence was signaled before
    /// the timeout elapsed, `Ok(FenceWaitResult::TimedOut)` if the timeout
    /// elapsed first, or an error if the wait was interrupted.
    pub fn wait_timeout(&self, timeout: Jiffies) -> Result<FenceWaitResult> {
        // SAFETY: The pointer is valid. We pass `false` for non-interruptible wait.
        let ret = unsafe {
            bindings::dma_fence_wait_timeout(self.inner.get(), false, timeout as isize)
        };
        if ret < 0 {
            // CAST: negative return is always a valid errno.
            Err(Error::from_errno(ret as i32))
        } else if ret > 0 {
            Ok(FenceWaitResult::Signaled)
        } else {
            Ok(FenceWaitResult::TimedOut)
        }
    }

    /// Returns the fence's sequence number.
    pub fn seqno(&self) -> u64 {
        // SAFETY: The pointer is valid per the type invariant.
        unsafe { (*self.inner.get()).seqno }
    }
}
