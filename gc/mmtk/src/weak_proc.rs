use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use mmtk::scheduler::GCWork;
use mmtk::scheduler::GCWorker;
use mmtk::scheduler::WorkBucketStage;
use mmtk::util::ObjectReference;
use mmtk::vm::ObjectTracerContext;

use crate::Ruby;
use crate::abi::GCThreadTLS;
use crate::upcalls;

pub struct WeakProcessor {
    non_parallel_obj_free_candidates: Mutex<Vec<ObjectReference>>,
    parallel_obj_free_candidates: Vec<Mutex<Vec<ObjectReference>>>,
    next_parallel_bucket: AtomicUsize,
    dead_obj_free_queue: Mutex<Vec<ObjectReference>>,
    free_drainer_lock: Mutex<()>,
    remaining_obj_free_packets: AtomicUsize,

    /// Objects that needs `obj_free` called when dying.
    /// If it is a bottleneck, replace it with a lock-free data structure,
    /// or add candidates in batch.
    weak_references: Mutex<Vec<ObjectReference>>,
}

impl Default for WeakProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl WeakProcessor {
    pub fn new() -> Self {
        Self {
            non_parallel_obj_free_candidates: Mutex::new(Vec::new()),
            parallel_obj_free_candidates: vec![Mutex::new(Vec::new())],
            next_parallel_bucket: AtomicUsize::new(0),
            dead_obj_free_queue: Mutex::new(Vec::new()),
            free_drainer_lock: Mutex::new(()),
            remaining_obj_free_packets: AtomicUsize::new(0),
            weak_references: Mutex::new(Vec::new()),
        }
    }

    pub fn init_parallel_obj_free_candidates(&mut self, num_workers: usize) {
        debug_assert_eq!(self.parallel_obj_free_candidates.len(), 1);

        for _ in 1..num_workers {
            self.parallel_obj_free_candidates
                .push(Mutex::new(Vec::new()));
        }
    }

    /// Add a batch of objects as candidates for `obj_free`.
    ///
    /// Amortizes mutex acquisition over the entire batch. Called when a
    /// mutator's local buffer is flushed (buffer full or stop-the-world).
    pub fn add_obj_free_candidates_batch(
        &self,
        objects: &[ObjectReference],
        can_parallel_free: bool,
    ) {
        if objects.is_empty() {
            return;
        }

        if can_parallel_free {
            let num_buckets = self.parallel_obj_free_candidates.len();
            let idx = self.next_parallel_bucket.fetch_add(1, Ordering::Relaxed) % num_buckets;
            self.parallel_obj_free_candidates[idx]
                .lock()
                .unwrap()
                .extend_from_slice(objects);
        } else {
            self.non_parallel_obj_free_candidates
                .lock()
                .unwrap()
                .extend_from_slice(objects);
        }
    }

    pub fn get_all_obj_free_candidates(&self) -> Vec<ObjectReference> {
        // let mut obj_free_candidates = self.obj_free_candidates.lock().unwrap();
        let mut all_obj_free_candidates = self
            .non_parallel_obj_free_candidates
            .lock()
            .unwrap()
            .to_vec();

        for candidates_mutex in &self.parallel_obj_free_candidates {
            all_obj_free_candidates.extend(candidates_mutex.lock().unwrap().to_vec());
        }

        std::mem::take(all_obj_free_candidates.as_mut())
    }

    pub fn add_weak_reference(&self, object: ObjectReference) {
        let mut weak_references = self.weak_references.lock().unwrap();
        weak_references.push(object);
    }

    pub fn weak_references_count(&self) -> usize {
        self.weak_references.lock().unwrap().len()
    }

    pub fn process_weak_stuff(
        &self,
        worker: &mut GCWorker<Ruby>,
        _tracer_context: impl ObjectTracerContext<Ruby>,
    ) {
        self.remaining_obj_free_packets.store(
            1 + self.parallel_obj_free_candidates.len(),
            Ordering::Release,
        );

        worker.add_work(
            WorkBucketStage::VMRefClosure,
            ProcessNonParallelObjFreeCanadidates {},
        );

        for index in 0..self.parallel_obj_free_candidates.len() {
            worker.add_work(
                WorkBucketStage::VMRefClosure,
                ProcessParallelObjFreeCandidates { index },
            );
        }

        worker.add_work(WorkBucketStage::VMRefClosure, ProcessWeakReferences);

        worker.add_work(WorkBucketStage::Prepare, UpdateFinalizerTable);

        let global_tables_count = crate::upcalls::global_tables_count();
        let work_packets = (0..global_tables_count)
            .map(|i| Box::new(UpdateGlobalTables { idx: i }) as _)
            .collect();

        worker.scheduler().work_buckets[WorkBucketStage::VMRefClosure].bulk_add(work_packets);

        worker.scheduler().work_buckets[WorkBucketStage::VMRefClosure]
            .bulk_add(vec![Box::new(UpdateWbUnprotectedObjectsList) as _]);
    }

    fn drain_dead_obj_free_queue(&self, wait_if_busy: bool) {
        loop {
            let guard = if wait_if_busy {
                self.free_drainer_lock.lock().unwrap()
            } else {
                match self.free_drainer_lock.try_lock() {
                    Ok(guard) => guard,
                    Err(_) => return,
                }
            };

            loop {
                let batch = {
                    let mut queue = self.dead_obj_free_queue.lock().unwrap();
                    if queue.is_empty() {
                        break;
                    }
                    std::mem::take(&mut *queue)
                };
                upcalls::free_objs(&batch);
            }

            drop(guard);

            if self.dead_obj_free_queue.lock().unwrap().is_empty() {
                return;
            }
        }
    }
}

fn process_obj_free_candidates(obj_free_candidates: &mut Vec<ObjectReference>) {
    let num_candidates = obj_free_candidates.len();
    let mut num_retained = 0;
    let may_move = crate::mmtk().get_plan().current_gc_may_move_object();
    let mut dead_objs = Vec::new();

    if may_move {
        obj_free_candidates.retain_mut(|object| {
            if object.is_reachable() {
                let new_object = object.forward();
                trace!("Forwarding obj_free candidate: {object} -> {new_object}");
                *object = new_object;
                num_retained += 1;
                true
            } else {
                dead_objs.push(*object);
                false
            }
        });
    } else {
        obj_free_candidates.retain(|object| {
            if object.is_reachable() {
                num_retained += 1;
                true
            } else {
                dead_objs.push(*object);
                false
            }
        });
    }

    upcalls::filter_dead_objs(&mut dead_objs);
    let num_need_obj_free = dead_objs.len();

    let weak_proc = &crate::binding().weak_proc;
    if !dead_objs.is_empty() {
        weak_proc
            .dead_obj_free_queue
            .lock()
            .unwrap()
            .append(&mut dead_objs);
    }

    let is_last = weak_proc
        .remaining_obj_free_packets
        .fetch_sub(1, Ordering::AcqRel)
        == 1;
    if is_last || num_need_obj_free > 0 {
        weak_proc.drain_dead_obj_free_queue(is_last);
    }

    probe::probe!(
        ruby_mmtk,
        process_obj_free_candidates,
        num_candidates,
        num_retained,
        num_need_obj_free,
    );
}

struct ProcessParallelObjFreeCandidates {
    index: usize,
}

impl GCWork<Ruby> for ProcessParallelObjFreeCandidates {
    fn do_work(&mut self, _worker: &mut GCWorker<Ruby>, _mmtk: &'static mmtk::MMTK<Ruby>) {
        let mut obj_free_candidates = crate::binding().weak_proc.parallel_obj_free_candidates
            [self.index]
            .try_lock()
            .expect("Lock for parallel_obj_free_candidates should not be held");

        process_obj_free_candidates(&mut obj_free_candidates);
    }
}

struct ProcessNonParallelObjFreeCanadidates;

impl GCWork<Ruby> for ProcessNonParallelObjFreeCanadidates {
    fn do_work(&mut self, _worker: &mut GCWorker<Ruby>, _mmtk: &'static mmtk::MMTK<Ruby>) {
        let mut obj_free_candidates = crate::binding()
            .weak_proc
            .non_parallel_obj_free_candidates
            .try_lock()
            .expect("Lock for non_parallel_obj_free_candidates should not be held");

        process_obj_free_candidates(&mut obj_free_candidates);
    }
}

struct ProcessWeakReferences;

impl GCWork<Ruby> for ProcessWeakReferences {
    fn do_work(&mut self, worker: &mut GCWorker<Ruby>, _mmtk: &'static mmtk::MMTK<Ruby>) {
        if crate::mmtk().get_plan().current_gc_may_move_object() {
            let gc_tls: &mut GCThreadTLS = unsafe { GCThreadTLS::from_vwt_check(worker.tls) };

            let visit_object = |target_object: ObjectReference, _pin| {
                debug_assert!(
                    mmtk::memory_manager::is_mmtk_object(target_object.to_raw_address()).is_some(),
                    "Destination is not an MMTk object"
                );

                target_object
                    .get_forwarded_object()
                    .unwrap_or(target_object)
            };

            gc_tls
                .object_closure
                .set_temporarily_and_run_code(visit_object, |_| {
                    self.process_weak_references(true);
                })
        } else {
            self.process_weak_references(false);
        }
    }
}

impl ProcessWeakReferences {
    fn process_weak_references(&mut self, moving_gc: bool) {
        let mut weak_references = crate::binding()
            .weak_proc
            .weak_references
            .try_lock()
            .expect("Mutators should not be holding the lock.");

        let num_weakrefs = weak_references.len();
        let mut num_retained = 0;

        weak_references.retain_mut(|object_ptr| {
            let object = object_ptr.get_forwarded_object().unwrap_or(*object_ptr);

            if object != *object_ptr {
                *object_ptr = object;
            }

            if object.is_reachable() {
                upcalls::handle_weak_references(object, moving_gc);
                num_retained += 1;
                true
            } else {
                false
            }
        });

        probe::probe!(
            ruby_mmtk,
            process_weak_references,
            num_weakrefs,
            num_retained
        );
    }
}

trait GlobalTableProcessingWork {
    fn process_table(&mut self);

    fn do_work(&mut self, worker: &mut GCWorker<Ruby>, _mmtk: &'static mmtk::MMTK<Ruby>) {
        let gc_tls = unsafe { GCThreadTLS::from_vwt_check(worker.tls) };

        // `hash_foreach_replace` depends on `gb_object_moved_p` which has to have the semantics
        // of `trace_object` due to the way it is used in `UPDATE_IF_MOVED`.
        let forward_object = |object: ObjectReference, _pin| {
            debug_assert!(
                mmtk::memory_manager::is_mmtk_object(object.to_raw_address()).is_some(),
                "{object} is not an MMTk object"
            );
            let result = object.forward();
            trace!("Forwarding reference: {object} -> {result}");
            result
        };

        gc_tls
            .object_closure
            .set_temporarily_and_run_code(forward_object, |_| {
                self.process_table();
            });
    }
}

struct UpdateFinalizerTable;
impl GlobalTableProcessingWork for UpdateFinalizerTable {
    fn process_table(&mut self) {
        crate::upcalls::update_finalizer_table();
    }
}
impl GCWork<Ruby> for UpdateFinalizerTable {
    fn do_work(&mut self, worker: &mut GCWorker<Ruby>, mmtk: &'static mmtk::MMTK<Ruby>) {
        GlobalTableProcessingWork::do_work(self, worker, mmtk);
    }
}

struct UpdateGlobalTables {
    idx: i32,
}
impl GlobalTableProcessingWork for UpdateGlobalTables {
    fn process_table(&mut self) {
        crate::upcalls::update_global_tables(
            self.idx,
            crate::mmtk().get_plan().current_gc_may_move_object(),
        )
    }
}
impl GCWork<Ruby> for UpdateGlobalTables {
    fn do_work(&mut self, worker: &mut GCWorker<Ruby>, mmtk: &'static mmtk::MMTK<Ruby>) {
        GlobalTableProcessingWork::do_work(self, worker, mmtk);
    }
}

struct UpdateWbUnprotectedObjectsList;

impl GCWork<Ruby> for UpdateWbUnprotectedObjectsList {
    fn do_work(&mut self, _worker: &mut GCWorker<Ruby>, _mmtk: &'static mmtk::MMTK<Ruby>) {
        let mut objects = crate::binding().wb_unprotected_objects.try_lock().expect(
            "Someone is holding the lock of wb_unprotected_objects during weak processing phase?",
        );

        let old_objects = std::mem::take(&mut *objects);

        debug!("Updating {} WB-unprotected objects", old_objects.len());

        for object in old_objects {
            if object.is_reachable() {
                // Forward and add back to the candidate list.
                let new_object = object.forward();
                trace!("Forwarding WB-unprotected object: {object} -> {new_object}");
                objects.insert(new_object);
            } else {
                trace!("Removing WB-unprotected object from list: {object}");
            }
        }

        debug!("Retained {} live WB-unprotected objects.", objects.len());
    }
}

// Provide a shorthand `object.forward()`.
trait Forwardable {
    fn forward(&self) -> Self;
}

impl Forwardable for ObjectReference {
    fn forward(&self) -> Self {
        self.get_forwarded_object().unwrap_or(*self)
    }
}
