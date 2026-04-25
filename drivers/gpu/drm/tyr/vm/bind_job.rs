// SPDX-License-Identifier: GPL-2.0 or MIT

//! VM bind jobs for asynchronous VM operations.

use core::ops::Range;

use kernel::{
    c_str,
    dma_buf::dma_fence::{
        DmaFenceWorkqueue,
        DriverDmaFence,
        DriverDmaFenceOps,
        Published, //
    },
    drm::job_queue::{
        JobRef,
        QueueOps,
        SubmitResult, //
    },
    prelude::*,
    sync::{
        aref::ARef,
        Arc, //
    },
};

use crate::vm::{
    Vm,
    VmMapFlags, //
};

/// Driver data for VM bind submit fences.
#[derive(Default)]
pub(crate) struct VmBindFenceData;

#[vtable]
impl DriverDmaFenceOps for VmBindFenceData {
    fn driver_name(&self) -> &'static CStr {
        c_str!("tyr")
    }

    fn timeline_name(&self) -> &'static CStr {
        c_str!("tyr_vm_bind")
    }
}

/// VM operation types for asynchronous VM bind.
pub(crate) enum VmOperation {
    /// Map a buffer object into the VM address space.
    Map {
        va_range: Range<u64>,
        bo: ARef<crate::gem::Bo>,
        bo_offset: u64,
        flags: VmMapFlags,
    },
    /// Unmap a VA range from the VM address space.
    Unmap { va_range: Range<u64> },
}

/// A VM bind job that performs asynchronous page table modifications.
pub(crate) struct VmBindJob {
    /// The VM being operated on.
    pub(crate) vm: Arc<Vm>,

    /// The operation to perform.
    pub(crate) operation: VmOperation,
}

impl VmBindJob {
    pub(crate) fn new(vm: Arc<Vm>, operation: VmOperation) -> Self {
        Self { vm, operation }
    }
}

// SAFETY: VmBindJob contains Arc<Vm> and ARef<Bo> which are Send+Sync.
unsafe impl Send for VmBindJob {}
// SAFETY: See above.
unsafe impl Sync for VmBindJob {}

/// Zero-sized handler for VM bind jobs.
pub(crate) struct VmBindJobHandler;

impl VmBindJobHandler {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl QueueOps for VmBindJobHandler {
    type Job = VmBindJob;
    type FenceData = VmBindFenceData;

    fn submit(
        &self,
        job: &JobRef<'_, VmBindJob>,
        fence: DriverDmaFence<VmBindFenceData, Published>,
        _wq: &DmaFenceWorkqueue,
    ) -> kernel::error::Result<SubmitResult<VmBindFenceData>> {
        let j = job.job;

        let result = match &j.operation {
            VmOperation::Map {
                va_range,
                bo,
                bo_offset,
                flags,
            } => {
                let size = va_range.end - va_range.start;
                j.vm.map_bo_range(bo, *bo_offset, size, va_range.start, *flags)
            }
            VmOperation::Unmap { va_range } => {
                let size = va_range.end - va_range.start;
                j.vm.unmap_range(va_range.start, size)
            }
        };

        if let Err(ref e) = result {
            pr_err!(
                "Async VM bind operation failed, marking VM as unusable: {:?}\n",
                e
            );
            j.vm.mark_unusable();
        }

        // Signal the fence immediately with the operation result.
        // VM bind jobs are synchronous within submit(); there is no hardware
        // completion event to wait for.
        fence.signal(result.map(|_| ()));
        Ok(SubmitResult::Submitted)
    }
}
