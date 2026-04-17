// SPDX-License-Identifier: GPL-2.0 or MIT
//! Firmware event processing.
//!
//! The firmware events are used to notify the driver of the overall progress of
//! the work currently submitted, as well as other scheduler-related events,
//! like device idleness, CSG/CS interrupts, fault decoding and etc.

use core::ops::Deref;
use core::sync::atomic::Ordering;

use kernel::{
    alloc::KVec,
    dma_fence::RawDmaFence,
    impl_has_work,
    prelude::*,
    sync::{
        aref::ARef,
        Arc, //
    },
    workqueue::WorkItem, //
};

use crate::{
    driver::{
        TyrDrmDevice,
        TyrDrmDeviceData, //
    },
    fw::{
        global::{
            cs,
            csg,
            csg::CommandStreamGroup,
            GlobalInterface, //
        },
        SharedSectionEntry, //
    },
    heap,
    regs::JOB_IRQ_GLOBAL_IF,
    sched::{
        csg::GroupState,
        group::State,
        Scheduler, //
    }, //
};

use super::{
    group::Group,
    syncs, //
};

impl Scheduler {
    fn process_tiler_oom(
        &mut self,
        _csg: &mut CommandStreamGroup,
        csg_id: u32,
        cs_id: u32,
        data: &TyrDrmDevice,
    ) -> Result {
        let slot = self.csg_slots[csg_id as usize].as_ref().ok_or(EINVAL)?;

        pr_info!(
            "Tiler OOM on CSG {} CS {} — deferring to workqueue\n",
            csg_id,
            cs_id,
        );

        slot.group.tiler_oom.fetch_or(1 << cs_id, Ordering::Relaxed);
        let _ = self.wq.enqueue::<_, 4>(ARef::from(data));

        Ok(())
    }

    pub(crate) fn process_events(&mut self, data: &TyrDrmDevice) -> Result {
        // TODO: we need to annotate this function with the dma signalling token.

        let fw = &data.fw;
        let mut events = self.events.take().unwrap_or_default();

        if events & JOB_IRQ_GLOBAL_IF != 0 {
            events &= !JOB_IRQ_GLOBAL_IF;
            fw.with_locked_global_iface(|glb| glb.process_global_irq())?;
        }

        fw.with_locked_global_iface(|glb| {
            while events != 0 {
                let csg_id = events.trailing_zeros();
                let mask = kernel::bits::bit_u32(csg_id);

                self.process_csg_irq(data, glb, csg_id)?;
                events &= !mask;
            }

            Ok(())
        })?;

        Ok(())
    }

    fn process_csg_irq(
        &mut self,
        data: &TyrDrmDevice,
        glb: &mut GlobalInterface,
        csg_id: u32,
    ) -> Result {
        // TODO: we need to annotate this function with the dma signalling token.

        let csg = glb.csg_mut(csg_id as usize).ok_or(EINVAL)?;

        let mut input = csg.read_input()?;
        let output = csg.read_output()?;

        let csg_events = (input.req ^ output.ack) & csg::constants::CSG_EVT_MASK;

        // // We may have no pending CSG/CS interrupts to process.
        if input.req == output.ack && output.irq_req == input.irq_ack {
            return Ok(());
        }

        let mut cs_irqs = output.irq_req ^ input.irq_ack;

        // Immediately set IRQ_ACK bits to be same as the IRQ_REQ bits before
        // examining the CS_ACK & CS_REQ bits. This would ensure that Host
        // doesn't miss an interrupt for the CS in the race scenario where
        // whilst Host is servicing an interrupt for the CS, firmware sends
        // another interrupt for that CS.
        input.irq_ack = output.irq_req;
        csg.write_input(input)?;

        let req = csg.input_request()?;
        let reenable_mask = csg::constants::CSG_SYNC_UPDATE;

        /* Use captured ack to avoid re-read race with FW setting SYNC_UPDATE. */
        req.update_reqs(output.ack, reenable_mask)?;
        let mut ring_cs_db_mask = 0;

        while cs_irqs != 0 {
            let cs_id = cs_irqs.trailing_zeros();
            let mask = kernel::bits::bit_u32(cs_id);

            let processed = self.process_cs_irq(csg, csg_id, cs_id, data)?;

            if processed {
                ring_cs_db_mask |= mask;
            }

            cs_irqs &= !mask;
        }

        if ring_cs_db_mask != 0 {
            let req = csg.doorbell_request()?;
            req.toggle_reqs(ring_cs_db_mask)?;
        }

        if csg_events & csg::constants::CSG_SYNC_UPDATE != 0 {
            let group = self.csg_slots[csg_id as usize]
                .as_mut()
                .ok_or(EINVAL)?
                .group
                .clone();

            self.unsynced_groups.push(group, GFP_KERNEL)?;

            let _ = self.wq.enqueue::<_, 3>(ARef::from(data));
        }

        glb.ring_csg_doorbell(csg_id as usize)
    }

    fn process_cs_irq(
        &mut self,
        csg: &mut CommandStreamGroup,
        csg_id: u32,
        cs_id: u32,
        data: &TyrDrmDevice,
    ) -> Result<bool> {
        let cs = csg.cs_mut(cs_id as usize).ok_or(EINVAL)?;

        let input = cs.read_input()?;
        let output = cs.read_output()?;

        let cs_events = (input.req ^ output.ack) & cs::constants::CS_EVT_MASK;

        let faulty =
            cs_events & cs::constants::CS_FATAL != 0 || cs_events & cs::constants::CS_FAULT != 0;

        if cs_events & cs::constants::CS_FATAL != 0 {
            cs.decode_fatal()?;
            if let Some(slot) = &mut self.csg_slots[csg_id as usize] {
                slot.group.with_locked_inner(|inner| {
                    inner.fatal_queues |= 1 << cs_id;
                    Ok(())
                })?;
            }
        }

        if cs_events & cs::constants::CS_FAULT != 0 {
            cs.decode_fault()?;
        }

        if cs_events & cs::constants::CS_TILER_OOM != 0 {
            self.process_tiler_oom(csg, csg_id, cs_id, data)?;
        }

        if faulty {
            // TODO: we cannot sleep in the signalling path.
            self.csg_slots[csg_id as usize]
                .as_mut()
                .ok_or(EINVAL)?
                .group
                .with_locked_inner(|inner| {
                    for job_fence in &inner.queues[cs_id as usize].in_flight_jobs {
                        // Just mark everything in flight as failed.
                        //
                        // This is not exactly the right thing to do, but while
                        // the driver is being developed, this will let us at
                        // least signal all fences, even if we have errored out.
                        //
                        // Also, there is no error recovery for now. If we have
                        // failed, we just want to stop everything and further
                        // debug the driver code.
                        job_fence.set_error(EINVAL);
                        job_fence.signal()?;
                    }

                    // Let's also mark this group as destroyed just so we don't
                    // take anymore work. We will come back to this when the
                    // driver is more developed.
                    inner.destroyed = true;
                    Ok(())
                })?;
        }

        let ring_db = cs_events & cs::constants::CS_FAULT != 0;
        Ok(ring_db)
    }

    pub(crate) fn set_events(&mut self, tdev: &TyrDrmDevice, events: u32) {
        let old_events = self.events.unwrap_or_default();
        self.events = Some(events | old_events);

        let _ = self.wq.enqueue::<_, 2>(ARef::from(tdev));
    }

    fn update_group(&mut self, group: Arc<Group>, _data: &TyrDrmDevice) -> Result {
        let mut no_in_flight_jobs = true;
        let mut csg_id = None;

        // TODO: we need to annotate this function with the dma signalling token.
        // TODO: we cannot sleep in the signalling path.
        group.with_locked_inner(|inner| {
            csg_id = inner.csg_id;
            for (queue_idx, queue) in inner.queues.iter_mut().enumerate() {
                let sync_offset = queue_idx * core::mem::size_of::<syncs::SyncObj64b>();
                let sync_obj = syncs::SyncObj64b::read(&mut inner.syncobjs, sync_offset)?;

                // TODO: this has to be moved somewhere else. It should probably
                // be in TyrDrmDeviceData, or anywhere else we can easily access from
                // here. It should also be protected by a SpinLock instead,
                // because we cannot sleep in the signalling path.
                let mut res = Ok(());
                queue.in_flight_jobs.retain(|fence| {
                    if sync_obj.seqno < fence.seqno() {
                        return true;
                    }

                    res = fence.signal();
                    false
                });
                res?;

                no_in_flight_jobs &= queue.in_flight_jobs.is_empty();
            }

            Ok(())
        })?;

        // TODO: we need to restore CS_EXTRACT when restarting groups, or else
        // this will re-execute the whole ringbuffer from the start.
        //
        // TODO: We should not remove IDLE groups if there's nothing to
        // schedule, as it's actually counter-productive to do so.
        //
        // For now, just disable this.
        //
        // if no_in_flight_jobs {
        //     self.mark_group_idle(group, data, csg_id)?;
        // }

        Ok(())
    }

    #[allow(dead_code)]
    fn mark_group_idle(
        &mut self,
        _group: Arc<Group>,
        data: &TyrDrmDevice,
        csg_id: Option<usize>,
    ) -> Result {
        // data.with_locked_mmu(|mmu| mmu.unbind_vm(&group.vm, &data.iomem))?;
        // self.idle_groups[group.priority as usize].push(group, GFP_KERNEL)?;
        if let Some(csg_idx) = csg_id {
            if let Some(slot) = &mut self.csg_slots[csg_idx] {
                slot.idle = true;
            } else {
                pr_warn!("Cannot mark empty slot {} idle\n", csg_idx);
            }
        }

        if let None = &self.resched_target {
            self.resched_target = Some(kernel::time::Instant::now());
            let _ = self.wq.enqueue::<_, 1>(ARef::from(data));
        }
        Ok(())
    }

    /// update group at `csg_idx` as it changes from `old_state` to `new_state`.
    fn handle_state_change(
        &mut self,
        new_state: State,
        old_state: State,
        data: &TyrDrmDevice,
        glb_iface: &mut GlobalInterface,
        csg_idx: usize,
    ) -> Result {
        self.process_csg_irq(data, glb_iface, csg_idx as _)?;
        self.csg_slots[csg_idx]
            .as_ref()
            .ok_or(EINVAL)?
            .group
            .with_locked_inner(|inner| {
                if new_state == State::Unknown {
                    //TODO: schedule reset
                }
                if new_state == State::Suspended {
                    // TODO: handle reg `status_blocked_reason` here
                }
                if old_state == State::Active {
                    let csg_iface = glb_iface.csg_mut(csg_idx).ok_or(EINVAL)?;
                    for (cs_idx, _) in inner.queues.iter_mut().enumerate() {
                        let cs_iface = csg_iface.cs_mut(cs_idx).ok_or(EINVAL)?;
                        pr_info!("Stopping cs id {}\n", cs_idx);
                        cs_iface.set_state(crate::sched::StreamState::Stop)?;
                    }
                }
                Ok(())
            })
    }

    /// inform the firmware of the changes of the group at `csg_idx` and update the group
    /// based on the response.
    pub(crate) fn sync_group_state(&mut self, data: &TyrDrmDevice, csg_idx: usize) -> Result {
        if csg_idx >= self.csg_slot_count as usize {
            pr_err!("sync_group: invalid group index {}", csg_idx);
            return Err(EINVAL);
        }
        if self.csg_slots[csg_idx].is_none() {
            pr_err!("sync_group: group slot is empty");
            return Err(EINVAL);
        }

        let slot = self.csg_slots[csg_idx].as_ref().ok_or(EINVAL)?;
        let is_idle = self.csg_slots[csg_idx].as_ref().ok_or(EINVAL)?.idle;
        let (old_state, can_run) = slot.group.with_locked_inner(|inner| {
            Ok((inner.state, {
                inner.state != State::Terminated
                    && inner.state != State::Unknown
                    && inner.destroyed == false
                    && inner.fatal_queues == 0
            }))
        })?;

        let update = if is_idle {
            if can_run {
                GroupState::Suspend
            } else {
                GroupState::Terminate
            }
        } else {
            if old_state == State::Suspended {
                GroupState::Resume
            } else {
                GroupState::Start
            }
        };

        let fw = &data.fw;
        fw.with_locked_global_iface(|glb_iface| {
            pr_info!(
                "Syncing group at csg_idx {}: {:?} -> {:?}\n",
                csg_idx,
                old_state,
                update
            );
            glb_iface.set_csg_state(csg_idx, update)?;
            glb_iface.ring_csg_doorbell(csg_idx)?;
            let output = glb_iface.read_output()?;
            let ack = output.ack;

            let new_state = match GroupState::try_from(ack) {
                Ok(GroupState::Start) => State::Active,
                Ok(GroupState::Resume) => State::Active,
                Ok(GroupState::Terminate) => State::Terminated,
                Ok(GroupState::Suspend) => State::Suspended,
                _ => State::Unknown,
            };
            if old_state == new_state {
                return Ok(());
            }
            self.handle_state_change(new_state, old_state, data, glb_iface, csg_idx)
        })?;

        Ok(())
    }
}

impl_has_work! {
    impl HasWork<TyrDrmDevice, 2> for TyrDrmDeviceData {
        self.fw_events_work
    }
}

impl WorkItem<2> for TyrDrmDeviceData {
    type Pointer = ARef<TyrDrmDevice>;

    fn run(this: Self::Pointer) {
        let _ = this.with_locked_scheduler(|sched| {
            sched.process_events(&*this).inspect_err(|e| {
                pr_err!("Failed to process firmware events: {}", e.to_errno());
            })
        });
    }
}

impl_has_work! {
    impl HasWork<TyrDrmDevice, 3> for TyrDrmDeviceData {
        self.group_upd_work
    }
}

impl WorkItem<3> for TyrDrmDeviceData {
    type Pointer = ARef<TyrDrmDevice>;

    fn run(this: Self::Pointer) {
        let _ = this.with_locked_scheduler(|sched| {
            while let Some(group) = sched.unsynced_groups.pop() {
                sched.update_group(group, &*this).inspect_err(|e| {
                    pr_err!("Failed to process firmware events: {}", e.to_errno());
                })?;
            }

            Ok(())
        });
    }
}

/// Data captured from firmware CS output registers for a pending TILER_OOM
/// event. Collected under the scheduler + global-interface locks and consumed
/// in the deferred workqueue handler after allocating a new heap chunk.
struct PendingOom {
    group:        Arc<super::group::Group>,
    csg_id:       usize,
    cs_id:        u32,
    /// CS output.ack value captured at OOM time; needed to form the ACK.
    saved_ack:    u32,
    heap_address: u64,
    vt_start:     u32,
    vt_end:       u32,
    frag_end:     u32,
}

impl_has_work! {
    impl HasWork<TyrDrmDevice, 4> for TyrDrmDeviceData {
        self.tiler_oom_work
    }
}

impl WorkItem<4> for TyrDrmDeviceData {
    type Pointer = ARef<TyrDrmDevice>;

    fn run(this: Self::Pointer) {
        let tdev = &*this;

        // Phase 1: collect pending TILER_OOM events and read CS output state.
        // Both the scheduler lock and global-interface lock are held here.
        let pending = this.with_locked_scheduler(|sched| {
            let mut pending: KVec<PendingOom> = KVec::new();
            tdev.fw.with_locked_global_iface(|glb| {
                for (csg_id, slot) in sched.csg_slots.iter().enumerate() {
                    let slot = match slot.as_ref() {
                        Some(s) => s,
                        None => continue,
                    };
                    let oom_mask = slot.group.tiler_oom.swap(0, Ordering::Relaxed);
                    if oom_mask == 0 {
                        continue;
                    }
                    for cs_id in 0u32..32 {
                        if oom_mask & (1 << cs_id) == 0 {
                            continue;
                        }
                        let csg = glb.csg_mut(csg_id).ok_or(EINVAL)?;
                        let cs = csg.cs_mut(cs_id as usize).ok_or(EINVAL)?;
                        let output = cs.read_output()?;
                        pending.push(
                            PendingOom {
                                group:        slot.group.clone(),
                                csg_id,
                                cs_id,
                                saved_ack:    output.ack,
                                heap_address: output.heap_address,
                                vt_start:     output.heap_vt_start,
                                vt_end:       output.heap_vt_end,
                                frag_end:     output.heap_frag_end,
                            },
                            GFP_KERNEL,
                        )?;
                    }
                }
                Ok(())
            })?;
            Ok(pending)
        });

        let pending = match pending {
            Ok(p) => p,
            Err(e) => {
                pr_err!("tiler_oom_work: failed to collect OOM events: {:?}\n", e);
                return;
            }
        };

        // Phase 2: allocate new heap chunks outside of any lock (may sleep).
        let mut chunk_vas: KVec<u64> = KVec::new();
        for oom in &pending {
            let va = oom
                .group
                .get_heap_pool()
                .ok_or(EINVAL)
                .and_then(|pool| {
                    pool.grow_heap_context(
                        tdev,
                        heap::ContextGrowArgs {
                            heap_gpu_va:            oom.heap_address,
                            renderpasses_in_flight: oom.vt_start.wrapping_sub(oom.frag_end),
                            pending_frag_count:     oom.vt_end.wrapping_sub(oom.frag_end),
                        },
                    )
                })
                .unwrap_or(0); // 0 → FW uses incremental-rendering fallback on ENOMEM

            if chunk_vas.push(va, GFP_KERNEL).is_err() {
                pr_err!("tiler_oom_work: failed to push chunk VA\n");
                return;
            }
        }

        // Phase 3: write new chunk VAs back into CS inputs and ACK TILER_OOM.
        // Re-acquire both locks.
        let _ = this.with_locked_scheduler(|sched| {
            tdev.fw.with_locked_global_iface(|glb| {
                for (i, oom) in pending.iter().enumerate() {
                    // Skip if the group was descheduled while we were allocating.
                    match sched.csg_slots[oom.csg_id].as_ref() {
                        Some(slot) if Arc::ptr_eq(&slot.group, &oom.group) => {}
                        _ => continue,
                    }

                    let new_chunk_va = chunk_vas[i];
                    let csg = glb.csg_mut(oom.csg_id).ok_or(EINVAL)?;

                    {
                        let cs = csg.cs_mut(oom.cs_id as usize).ok_or(EINVAL)?;
                        let mut input = cs.read_input()?;
                        input.heap_start = new_chunk_va;
                        input.heap_end = new_chunk_va;
                        cs.write_input(input)?;
                        let req = cs.input_request()?;
                        req.update_reqs(oom.saved_ack, cs::constants::CS_TILER_OOM)?;
                    } // cs dropped — CSG borrow released

                    // Ring the CS doorbell to wake the queue.
                    let doorbell = csg.doorbell_request()?;
                    doorbell.toggle_reqs(1 << oom.cs_id)?;
                    drop(doorbell);
                    drop(csg); // release GLB borrow before ring_csg_doorbell

                    glb.ring_csg_doorbell(oom.csg_id)?;
                }
                Ok(())
            })
        });
    }
}
