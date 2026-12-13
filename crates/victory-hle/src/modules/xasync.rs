//! XTaskQueue and XAsync: the runtime's callback queues and async-call
//! blocks, served as the task-queue provider's object from `QueryApiImpl`.
//!
//! As documented for the public API: a queue has a work port and a
//! completion port, each dispatched manually (the title calls dispatch),
//! on a thread pool, serialised on one thread, or immediately on the
//! submitting thread. A null queue handle means the process queue. An
//! async block's system area holds its status and result size, so both
//! stay readable after our state for the call is gone.
//!
//! Queue lifetime pinning (`#5490`), `XTaskQueueTerminate` per-queue work
//! accounting & delayed wakeup (`#2217`), `XAsyncComplete`/`XAsyncGetResult`
//! concurrency fixes (`#2287`), `#4913` async-work guard, host `background()` /
//! `pending_status()` (`VODKA v0.7.0`), `pending_with` `Arc<PendingData>` UAF
//! fix, and `FlatBytes` (`LarpCity v1.3.x`, GPL-3.0-or-later), preserving
//! VIctory's blocking `Monitors` registry, `is_current` ABA guard, universal
//! `Call.queue` pinning, and `zeroed(block)` abandoned-result recovery.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::xgameruntime::{Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing};

/// The task-queue provider; it is also the interface id titles ask for.
pub const PROVIDER: Guid = Guid {
    data1: 0x073b_7dcb,
    data2: 0x1fcf,
    data3: 0x4030,
    data4: [0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28],
};

pub const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
pub const E_ABORT: HRESULT = 0x8000_4004_u32 as i32;
pub const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007A_u32 as i32;
pub const E_ILLEGAL_METHOD_CALL: HRESULT = 0x8000_000E_u32 as i32;

const WORK: u32 = 0;
const COMPLETION: u32 = 1;
const INFINITE: u32 = u32::MAX;

type Callback = extern "system" fn(*mut c_void, bool);
type MonitorCallback = extern "system" fn(*mut c_void, *const Queue, u32);
type TerminatedCallback = extern "system" fn(*mut c_void);
type CompletionRoutine = extern "system" fn(*mut AsyncBlock);
type Provider = extern "system" fn(u32, *const ProviderData) -> HRESULT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Manual,
    ThreadPool,
    Serialized,
    Immediate,
}

impl Mode {
    fn from_raw(mode: u32) -> Option<Mode> {
        [
            Mode::Manual,
            Mode::ThreadPool,
            Mode::Serialized,
            Mode::Immediate,
        ]
        .get(mode as usize)
        .copied()
    }
}

/// A queued callback or provider work tied to the call that scheduled it.
enum TaskCallback {
    Queue(Callback),
    /// Captured before status publication (`#5490`).
    Completion(CompletionRoutine),
    /// Adapted from s3lverd's larp `#4913` / VODKA v0.7.0. Dropping a rejected
    /// or discarded task releases its call.
    AsyncWork(Arc<Call>),
    Background(Background),
}

/// A callback and its context (addresses, so tasks can cross threads).
struct Task {
    context: usize,
    callback: TaskCallback,
}

impl Task {
    fn new(context: *mut c_void, callback: Callback) -> Task {
        Task {
            context: context as usize,
            callback: TaskCallback::Queue(callback),
        }
    }

    fn completion(block: *mut AsyncBlock, routine: CompletionRoutine) -> Task {
        Task {
            context: block as usize,
            callback: TaskCallback::Completion(routine),
        }
    }

    fn run(self, canceled: bool) {
        match self.callback {
            TaskCallback::Queue(callback) => callback(self.context as *mut c_void, canceled),
            TaskCallback::Completion(routine) => routine(self.context as *mut AsyncBlock),
            TaskCallback::Background(work) => work(),
            TaskCallback::AsyncWork(scheduled) => {
                let block = self.context as *mut AsyncBlock;
                // The block may have been freed or reused while this task waited (`#4913`).
                if !is_current(&scheduled, block) || lock(&scheduled.state).completing {
                    return;
                }
                let hr = if canceled {
                    E_ABORT
                } else {
                    scheduled.provider(OP_DO_WORK, block, 0, std::ptr::null_mut())
                };
                if hr != E_PENDING {
                    complete_call(scheduled, block, hr, 0);
                }
            }
        }
    }
}

/// A termination callback and its context.
struct TermCallback {
    context: usize,
    callback: usize,
}

impl TermCallback {
    fn new(context: *mut c_void, callback: TerminatedCallback) -> Self {
        Self {
            context: context as usize,
            callback: callback as usize,
        }
    }

    fn run(self) {
        // SAFETY: built from a `TerminatedCallback` in `new`.
        let callback: TerminatedCallback = unsafe { std::mem::transmute(self.callback) };
        callback(self.context as *mut c_void);
    }
}

#[derive(Default)]
struct TermState {
    terminated: bool,
    outstanding: usize,
    pending_callbacks: Vec<TermCallback>,
    running_callbacks: usize,
}

/// Per-queue termination and outstanding-work state owned independently of
/// [`Queue`] and [`Port`] so queued [`ScheduledTask`]s never form a strong
/// reference cycle back to their `Queue` (`#2217`).
struct QueueAccounting {
    terminated: AtomicBool,
    term: Mutex<TermState>,
    term_cv: Condvar,
}

impl QueueAccounting {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            terminated: AtomicBool::new(false),
            term: Mutex::default(),
            term_cv: Condvar::new(),
        })
    }

    fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }

    fn try_acquire_work(self: &Arc<Self>) -> Option<WorkGuard> {
        let mut term = lock(&self.term);
        if term.terminated {
            return None;
        }
        term.outstanding += 1;
        Some(WorkGuard(Some(Arc::clone(self))))
    }

    fn wait_delay(&self, deadline: Instant) -> bool {
        let mut term = lock(&self.term);
        while !term.terminated {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let (guard, result) = self
                .term_cv
                .wait_timeout(term, remaining)
                .unwrap_or_else(|e| e.into_inner());
            term = guard;
            if result.timed_out() {
                return term.terminated;
            }
        }
        true
    }

    fn take_ready_termination_callbacks(
        self: &Arc<Self>,
        term: &mut TermState,
    ) -> Option<Background> {
        if !term.terminated || term.outstanding != 0 || term.pending_callbacks.is_empty() {
            return None;
        }
        let callbacks = std::mem::take(&mut term.pending_callbacks);
        term.running_callbacks += 1;
        let guard = RunningCallbackGuard(Arc::clone(self));
        Some(Box::new(move || {
            let _guard = guard;
            for callback in callbacks {
                callback.run();
            }
        }))
    }

    fn dispatch_pending_termination_callbacks(self: &Arc<Self>) {
        let dispatch = {
            let mut term = lock(&self.term);
            self.take_ready_termination_callbacks(&mut term)
        };
        if let Some(dispatch) = dispatch {
            background_or_inline(dispatch);
        }
    }
}

/// Tracks one outstanding piece of work belonging to a [`Queue`].
///
/// Created atomically while checking `!terminated`, and dropped only after
/// the callback has returned (or been rejected before `submit` succeeded).
struct WorkGuard(Option<Arc<QueueAccounting>>);

impl WorkGuard {
    fn accounting(&self) -> &Arc<QueueAccounting> {
        self.0.as_ref().expect("live work guard")
    }

    // A disk worker must be able to release the reservation without running
    // title code, even when it makes termination callbacks runnable.
    fn release(&mut self) -> Option<Background> {
        let accounting = self.0.take()?;
        let mut term = lock(&accounting.term);
        term.outstanding -= 1;
        if term.outstanding == 0 {
            accounting.term_cv.notify_all();
            accounting.take_ready_termination_callbacks(&mut term)
        } else {
            None
        }
    }
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        if let Some(dispatch) = self.release() {
            background_or_inline(dispatch);
        }
    }
}

/// Tracks one executing termination callback so `XTaskQueueTerminate(wait=true)`
/// returns only after termination callbacks have finished.
struct RunningCallbackGuard(Arc<QueueAccounting>);

impl Drop for RunningCallbackGuard {
    fn drop(&mut self) {
        let mut term = lock(&self.0.term);
        term.running_callbacks -= 1;
        if term.running_callbacks == 0 {
            self.0.term_cv.notify_all();
        }
    }
}

/// A task bound to the [`Queue`] it was submitted through via its independent
/// [`QueueAccounting`] token.
struct ScheduledTask {
    task: Task,
    work: WorkGuard,
}

impl ScheduledTask {
    fn belongs_to(&self, accounting: &Arc<QueueAccounting>) -> bool {
        Arc::ptr_eq(self.work.accounting(), accounting)
    }

    fn is_canceled(&self) -> bool {
        self.work.accounting().is_terminated()
    }

    fn run(self, canceled: bool) {
        let Self { task, work } = self;
        task.run(canceled);
        drop(work);
    }
}

fn drain_queue_tasks(
    deque: &mut VecDeque<ScheduledTask>,
    accounting: &Arc<QueueAccounting>,
) -> Vec<ScheduledTask> {
    let mut removed = Vec::new();
    let len = deque.len();
    for _ in 0..len {
        if let Some(task) = deque.pop_front() {
            if task.belongs_to(accounting) {
                removed.push(task);
            } else {
                deque.push_back(task);
            }
        }
    }
    removed
}

struct Port {
    mode: Mode,
    tasks: Mutex<VecDeque<ScheduledTask>>,
    ready: Condvar,
}

impl Port {
    fn new(mode: Mode) -> Arc<Port> {
        let port = Arc::new(Port {
            mode,
            tasks: Mutex::default(),
            ready: Condvar::new(),
        });
        if mode == Mode::Serialized {
            // The worker ends once it holds the last reference (every queue
            // using the port is closed) and nothing is left to run.
            let worker = port.clone();
            std::thread::spawn(move || {
                super::kernel::title_thread();
                loop {
                    match worker.take(1000, || false) {
                        Some(task) => {
                            let canceled = task.is_canceled();
                            task.run(canceled);
                        }
                        None if Arc::strong_count(&worker) == 1 => break,
                        None => {}
                    }
                }
            });
        }
        port
    }

    fn submit(&self, task: ScheduledTask) -> Result<(), ScheduledTask> {
        match self.mode {
            Mode::Immediate => {
                if task.is_canceled() {
                    return Err(task);
                }
                task.run(false);
                Ok(())
            }
            Mode::ThreadPool => POOL.submit(task),
            Mode::Manual | Mode::Serialized => {
                let mut tasks = lock(&self.tasks);
                if task.is_canceled() {
                    return Err(task);
                }
                tasks.push_back(task);
                drop(tasks);
                self.ready.notify_one();
                Ok(())
            }
        }
    }

    fn drain_owner(&self, accounting: &Arc<QueueAccounting>) -> Vec<ScheduledTask> {
        let mut tasks = lock(&self.tasks);
        let removed = drain_queue_tasks(&mut tasks, accounting);
        drop(tasks);
        // Dispatches waiting on this queue end: nothing more will come.
        // (Those of other queues on the port see theirs is open and wait
        // on.) After the lock above, so none misses both flag and wake.
        self.ready.notify_all();
        removed
    }

    /// The next queued task, waiting up to `timeout_ms`, or until `ended`
    /// (checked whenever the port is woken) says no task will come.
    fn take(&self, timeout_ms: u32, ended: impl Fn() -> bool) -> Option<ScheduledTask> {
        let waiting = |t: &mut VecDeque<ScheduledTask>| t.is_empty() && !ended();
        let tasks = lock(&self.tasks);
        let mut tasks = if timeout_ms == INFINITE {
            self.ready
                .wait_while(tasks, waiting)
                .unwrap_or_else(|e| e.into_inner())
        } else {
            let timeout = Duration::from_millis(timeout_ms.into());
            self.ready
                .wait_timeout_while(tasks, timeout, waiting)
                .unwrap_or_else(|e| e.into_inner())
                .0
        };
        if ended() {
            return None;
        }
        tasks.pop_front()
    }
}

/// The thread pool behind thread-pool ports: idle workers are reused, and a
/// new one starts whenever more tasks wait than workers idle, so a callback
/// that blocks on another never starves it. Workers stay for reuse.
struct Pool {
    /// Queued tasks and the number of idle workers.
    state: Mutex<(VecDeque<ScheduledTask>, usize)>,
    ready: Condvar,
}

static POOL: Pool = Pool {
    state: Mutex::new((VecDeque::new(), 0)),
    ready: Condvar::new(),
};

impl Pool {
    fn submit(&'static self, task: ScheduledTask) -> Result<(), ScheduledTask> {
        let mut state = lock(&self.state);
        if task.is_canceled() {
            return Err(task);
        }
        if state.0.len() >= state.1 {
            // Refuse before enqueueing on launch failure. A completion can
            // still use complete_call's inline fallback.
            let worker = std::thread::Builder::new().spawn(move || {
                super::kernel::title_thread();
                self.work()
            });
            if worker.is_err() {
                return Err(task);
            }
        } else {
            self.ready.notify_one();
        }
        state.0.push_back(task);
        Ok(())
    }

    fn drain_owner(&self, accounting: &Arc<QueueAccounting>) -> Vec<ScheduledTask> {
        let mut state = lock(&self.state);
        drain_queue_tasks(&mut state.0, accounting)
    }

    fn work(&self) {
        let mut state = lock(&self.state);
        loop {
            while state.0.is_empty() {
                state.1 += 1;
                state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
                state.1 -= 1;
            }
            let task = state.0.pop_front();
            drop(state);
            if let Some(task) = task {
                let canceled = task.is_canceled();
                task.run(canceled);
            }
            state = lock(&self.state);
        }
    }
}

/// One registered monitor callback and its live invocations.
struct Monitor {
    token: u64,
    context: usize,
    callback: usize,
    /// Unregistered: no new invocation may start; the entry stays until
    /// every in-flight invocation returns so `XTaskQueueUnregisterMonitor`
    /// can wait for them.
    removed: bool,
    /// Threads currently executing this monitor callback (one entry per
    /// active frame, supporting recursive delivery on the same thread).
    running: Vec<std::thread::ThreadId>,
}

#[derive(Default)]
struct Monitors {
    entries: Mutex<Vec<Monitor>>,
    done: Condvar,
}

impl Monitors {
    fn register(&self, token: u64, context: usize, callback: usize) {
        lock(&self.entries).push(Monitor {
            token,
            context,
            callback,
            removed: false,
            running: Vec::new(),
        });
    }

    fn notify(&self, queue: *const Queue, port: u32) {
        // Snapshot currently registered tokens so monitors added mid-callback
        // are not invoked for an earlier submission, while re-checking each
        // entry right before calling it so a monitor unregistered meanwhile
        // never starts.
        let tokens: Vec<u64> = {
            let entries = lock(&self.entries);
            if entries.is_empty() {
                return;
            }
            entries
                .iter()
                .filter(|m| !m.removed)
                .map(|m| m.token)
                .collect()
        };
        let me = std::thread::current().id();
        for token in tokens {
            let invocation = {
                let mut entries = lock(&self.entries);
                entries
                    .iter_mut()
                    .find(|m| m.token == token && !m.removed)
                    .map(|m| {
                        m.running.push(me);
                        (m.context, m.callback)
                    })
            };
            let Some((context, callback)) = invocation else {
                continue;
            };
            struct Active<'a> {
                monitors: &'a Monitors,
                token: u64,
                thread: std::thread::ThreadId,
            }
            impl Drop for Active<'_> {
                fn drop(&mut self) {
                    let mut entries = lock(&self.monitors.entries);
                    if let Some(pos) = entries.iter().position(|m| m.token == self.token) {
                        let entry = &mut entries[pos];
                        if let Some(i) = entry.running.iter().position(|&t| t == self.thread) {
                            entry.running.swap_remove(i);
                        }
                        if entry.removed && entry.running.is_empty() {
                            entries.remove(pos);
                            self.monitors.done.notify_all();
                        }
                    }
                }
            }
            let _active = Active {
                monitors: self,
                token,
                thread: me,
            };
            // SAFETY: stored from a `MonitorCallback` in `XTaskQueueRegisterMonitor`.
            let callback: MonitorCallback = unsafe { std::mem::transmute(callback) };
            callback(context as *mut c_void, queue, port);
        }
    }

    fn unregister(&self, token: u64) {
        let me = std::thread::current().id();
        let mut entries = lock(&self.entries);
        let Some(pos) = entries.iter().position(|m| m.token == token) else {
            return;
        };
        entries[pos].removed = true;
        if entries[pos].running.is_empty() {
            entries.remove(pos);
            return;
        }
        // A thread already inside this monitor callback cannot wait for itself
        // (or another thread simultaneously self-unregistering) without
        // deadlocking; external callers wait until every active invocation
        // returns and removes the entry.
        if entries[pos].running.contains(&me) {
            return;
        }
        drop(
            self.done
                .wait_while(entries, |entries| entries.iter().any(|m| m.token == token))
                .unwrap_or_else(|e| e.into_inner()),
        );
    }
}

/// A queue handle is `Arc::into_raw` of this; duplicating and closing a
/// handle add and drop a reference.
pub struct Queue {
    ports: [Arc<Port>; 2],
    monitors: Monitors,
    accounting: Arc<QueueAccounting>,
}

impl Queue {
    fn new(ports: [Arc<Port>; 2]) -> Arc<Queue> {
        Arc::new(Queue {
            ports,
            monitors: Monitors::default(),
            accounting: QueueAccounting::new(),
        })
    }

    fn is_terminated(&self) -> bool {
        self.accounting.is_terminated()
    }

    fn submit(self: &Arc<Self>, port: u32, delay_ms: u32, task: Task) -> HRESULT {
        if port > COMPLETION {
            return E_INVALIDARG;
        }
        let Some(work) = self.accounting.try_acquire_work() else {
            return E_ABORT;
        };
        let scheduled = ScheduledTask { task, work };
        if delay_ms == 0 {
            if let Err(scheduled) = self.deliver(port, scheduled) {
                drop(scheduled);
                return E_ABORT;
            }
        } else {
            let queue = self.clone();
            let deadline = Instant::now() + Duration::from_millis(delay_ms.into());
            std::thread::spawn(move || {
                super::kernel::title_thread();
                if queue.accounting.wait_delay(deadline) {
                    scheduled.run(true);
                } else if let Err(scheduled) = queue.deliver(port, scheduled) {
                    scheduled.run(true);
                }
            });
        }
        S_OK
    }

    /// Delivers `task` unless the queue was terminated; returns `Err(task)` if terminated.
    fn deliver(self: &Arc<Self>, port: u32, task: ScheduledTask) -> Result<(), ScheduledTask> {
        self.ports[port as usize].submit(task)?;
        self.monitors.notify(Arc::as_ptr(self), port);
        Ok(())
    }

    fn drain_pending_tasks(&self) -> Vec<ScheduledTask> {
        let mut pending = Vec::new();
        let mut uses_pool = false;
        for port in &self.ports {
            if port.mode == Mode::ThreadPool {
                uses_pool = true;
            }
            pending.extend(port.drain_owner(&self.accounting));
        }
        if uses_pool {
            pending.extend(POOL.drain_owner(&self.accounting));
        }
        pending
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) type Background = Box<dyn FnOnce() + Send>;

/// Host work bypasses the title's ports. Return the task intact on refusal
/// so the caller can choose a safe point for reentrant inline delivery.
pub(super) fn background(work: Background) -> Result<(), Background> {
    static HOST: LazyLock<Arc<QueueAccounting>> = LazyLock::new(QueueAccounting::new);
    let task = Task {
        context: 0,
        callback: TaskCallback::Background(work),
    };
    let work = HOST.try_acquire_work().expect("host pool never terminates");
    POOL.submit(ScheduledTask { task, work })
        .map_err(|rejected| match rejected.task.callback {
            TaskCallback::Background(work) => work,
            _ => unreachable!("submitted host work"),
        })
}

fn background_or_inline(work: Background) {
    if let Err(work) = background(work) {
        work();
    }
}

/// The process queue: `None` until first used (then a thread-pool queue),
/// `Some(None)` once the title clears it.
static PROCESS_QUEUE: Mutex<Option<Option<Arc<Queue>>>> = Mutex::new(None);

fn process_queue() -> Option<Arc<Queue>> {
    lock(&PROCESS_QUEUE)
        .get_or_insert_with(|| {
            Some(Queue::new([
                Port::new(Mode::ThreadPool),
                Port::new(Mode::ThreadPool),
            ]))
        })
        .clone()
}

/// A new reference to the queue behind `handle` (null: the process queue).
fn queue(handle: *const Queue) -> Option<Arc<Queue>> {
    if handle.is_null() {
        return process_queue();
    }
    // SAFETY: a handle we returned, which the title has not closed.
    unsafe {
        Arc::increment_strong_count(handle);
        Some(Arc::from_raw(handle))
    }
}

pub fn XTaskQueueCreate(work: u32, completion: u32, out: *mut *const Queue) -> HRESULT {
    let (Some(work), Some(completion)) = (Mode::from_raw(work), Mode::from_raw(completion)) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let queue = Queue::new([Port::new(work), Port::new(completion)]);
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(Arc::into_raw(queue)) };
    S_OK
}

/// A port handle points at the port, which its queue keeps alive.
pub fn XTaskQueueGetPort(handle: *const Queue, port: u32, out: *mut *const c_void) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    if port > COMPLETION || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(Arc::as_ptr(&queue.ports[port as usize]).cast()) };
    S_OK
}

pub fn XTaskQueueCreateComposite(
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    if work.is_null() || completion.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let port = |p: *const c_void| {
        // SAFETY: a port handle from `XTaskQueueGetPort`, whose queue is open.
        unsafe {
            Arc::increment_strong_count(p.cast::<Port>());
            Arc::from_raw(p.cast::<Port>())
        }
    };
    let queue = Queue::new([port(work), port(completion)]);
    // SAFETY: checked non-null.
    unsafe { out.write(Arc::into_raw(queue)) };
    S_OK
}

pub fn XTaskQueueDuplicateHandle(handle: *const Queue, out: *mut *const Queue) -> HRESULT {
    match queue(handle) {
        Some(queue) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(Arc::into_raw(queue)) };
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

pub fn XTaskQueueCloseHandle(handle: *const Queue) {
    if !handle.is_null() {
        // SAFETY: a handle we returned; this drops its reference.
        unsafe { Arc::decrement_strong_count(handle) };
    }
}

/// Runs one queued callback of a manual port; false if none came in time,
/// or none can come: the queue was terminated (which ends a wait under way,
/// as a dispatcher thread's loop expects).
pub fn XTaskQueueDispatch(handle: *const Queue, port: u32, timeout_ms: u32) -> bool {
    let Some(queue) = queue(handle) else {
        return false;
    };
    let Some(port) = queue.ports.get(port as usize) else {
        return false;
    };
    if port.mode != Mode::Manual || queue.is_terminated() {
        return false;
    }
    match port.take(timeout_ms, || queue.is_terminated()) {
        Some(task) => {
            let canceled = task.is_canceled();
            task.run(canceled);
            true
        }
        None => false,
    }
}

pub fn XTaskQueueSubmitDelayedCallback(
    handle: *const Queue,
    port: u32,
    delay_ms: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    match (queue(handle), callback) {
        (Some(queue), Some(callback)) => queue.submit(port, delay_ms, Task::new(context, callback)),
        _ => E_INVALIDARG,
    }
}

/// Cancels what is still queued for this queue (callbacks see `canceled`),
/// refuses new work, and invokes `callback` after all outstanding work for
/// this queue has finished (`#2217`).
///
/// With `wait == true`, blocks until all outstanding work is canceled or
/// completed and `callback` (plus any previously registered termination
/// callbacks) has returned. With `wait == false`, returns promptly and runs
/// cancellation/termination callbacks asynchronously.
pub fn XTaskQueueTerminate(
    handle: *const Queue,
    wait: bool,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    let mut term_cb = callback.map(|cb| TermCallback::new(context, cb));
    let accounting = Arc::clone(&queue.accounting);
    {
        let mut term = lock(&accounting.term);
        term.terminated = true;
        accounting.terminated.store(true, Ordering::Release);
        if !wait
            && let Some(cb) = term_cb.take()
        {
            term.pending_callbacks.push(cb);
        }
        accounting.term_cv.notify_all();
    }
    let pending = queue.drain_pending_tasks();
    if !wait {
        if !pending.is_empty() {
            background_or_inline(Box::new(move || {
                for task in pending {
                    task.run(true);
                }
            }));
        }
        accounting.dispatch_pending_termination_callbacks();
        return S_OK;
    }

    for task in pending {
        task.run(true);
    }
    accounting.dispatch_pending_termination_callbacks();
    let sync_cb = {
        let term = lock(&accounting.term);
        let mut term = accounting
            .term_cv
            .wait_while(term, |t| {
                t.outstanding > 0 || t.running_callbacks > 0 || !t.pending_callbacks.is_empty()
            })
            .unwrap_or_else(|e| e.into_inner());
        term_cb.map(|cb| {
            term.running_callbacks += 1;
            (cb, RunningCallbackGuard(Arc::clone(&accounting)))
        })
    };
    if let Some((cb, guard)) = sync_cb {
        cb.run();
        drop(guard);
    }
    S_OK
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

pub fn XTaskQueueRegisterMonitor(
    handle: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    let (Some(queue), Some(callback)) = (queue(handle), callback) else {
        return E_INVALIDARG;
    };
    if token.is_null() {
        return E_INVALIDARG;
    }
    let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    // Write `*token` before publishing the monitor so a callback invoked
    // immediately on another thread can already observe its own token.
    // SAFETY: checked non-null.
    unsafe { token.write(id) };
    queue
        .monitors
        .register(id, context as usize, callback as usize);
    S_OK
}

pub fn XTaskQueueUnregisterMonitor(handle: *const Queue, token: u64) {
    if let Some(queue) = queue(handle) {
        queue.monitors.unregister(token);
    }
}

/// A new handle to the process queue, if there is one.
pub fn XTaskQueueGetCurrentProcessTaskQueue(out: *mut *const Queue) -> bool {
    let found = process_queue();
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(found.clone().map_or(std::ptr::null(), Arc::into_raw)) };
    }
    found.is_some()
}

pub fn XTaskQueueSetCurrentProcessTaskQueue(handle: *const Queue) {
    let new = if handle.is_null() {
        None
    } else {
        queue(handle)
    };
    *lock(&PROCESS_QUEUE) = Some(new);
}

/// An async block: what the title fills in, then the system area.
#[repr(C)]
pub struct AsyncBlock {
    pub queue: *const Queue,
    pub context: *mut c_void,
    pub callback: Option<CompletionRoutine>,
    /// Ours: [unused, status, result size, unused].
    pub internal: [usize; 4],
}

#[repr(C)]
pub struct ProviderData {
    pub block: *mut AsyncBlock,
    pub buffer_size: usize,
    pub buffer: *mut c_void,
    pub context: *mut c_void,
}

const OP_BEGIN: u32 = 0;
const OP_DO_WORK: u32 = 1;
const OP_GET_RESULT: u32 = 2;
const OP_CANCEL: u32 = 3;
const OP_CLEANUP: u32 = 4;

/// Host work runs outside the title queue. Keep its completion port alive
/// and count the operation even when the title only waits for status.
struct PendingCompletion {
    queue: Arc<Queue>,
    routine: Option<CompletionRoutine>,
    work: WorkGuard,
}

#[derive(Default)]
struct CallState {
    completing: bool,
    result: Option<HRESULT>,
    taking_result: bool,
    /// Pinned queue reference retained at `XAsyncBegin` so closing the handle
    /// before completion never causes a UAF in `publish_call` (`#5490`), and
    /// taken at publication so queued `TaskCallback::AsyncWork(Arc<Call>)`
    /// tasks never form a strong reference cycle back to `Queue` (`#4913`).
    queue: Option<Arc<Queue>>,
    pending: Option<PendingCompletion>,
}

/// One call in flight, until its result is taken or it fails.
struct Call {
    provider: Provider,
    context: usize,
    identity: usize,
    state: Mutex<CallState>,
    finished: Condvar,
}

impl Call {
    fn provider(
        &self,
        op: u32,
        block: *mut AsyncBlock,
        size: usize,
        buffer: *mut c_void,
    ) -> HRESULT {
        let data = ProviderData {
            block,
            buffer_size: size,
            buffer,
            context: self.context as *mut c_void,
        };
        (self.provider)(op, &data)
    }
}

/// Calls by block address.
///
/// Lock order across the module: always acquire `CALLS` before `call.state`.
static CALLS: LazyLock<Mutex<HashMap<usize, Arc<Call>>>> = LazyLock::new(Default::default);

fn call(block: *mut AsyncBlock) -> Option<Arc<Call>> {
    lock(&CALLS).get(&(block as usize)).cloned()
}

/// Whether `call` is still the call in flight on `block`: once it is over,
/// the title may begin another call on the same block.
fn is_current(call: &Arc<Call>, block: *mut AsyncBlock) -> bool {
    lock(&CALLS)
        .get(&(block as usize))
        .is_some_and(|current| Arc::ptr_eq(current, call))
}

/// The block's status and result-size words.
fn words(block: *mut AsyncBlock) -> (&'static AtomicUsize, &'static AtomicUsize) {
    // SAFETY: the title's block outlives the call; its system area is ours.
    unsafe {
        let internal = std::ptr::addr_of_mut!((*block).internal).cast::<AtomicUsize>();
        (&*internal.add(1), &*internal.add(2))
    }
}

fn status(block: *mut AsyncBlock) -> HRESULT {
    words(block).0.load(Ordering::Acquire) as u32 as i32
}

/// Whether the block's system area is all zero, as in a block not yet used.
fn zeroed(block: *mut AsyncBlock) -> bool {
    // SAFETY: the title's block, whose system area is ours to read.
    unsafe { std::ptr::addr_of!((*block).internal).read_volatile() == [0; 4] }
}

pub fn XAsyncBegin(
    block: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    _identity_name: *const u8,
    provider: Option<Provider>,
) -> HRESULT {
    let Some(provider) = provider else {
        return E_INVALIDARG;
    };
    let call = match register(block, context, identity, Registration::Provider(provider)) {
        Ok(call) => call,
        Err(hr) => return hr,
    };
    // A failed begin fails the call, so the completion routine still runs.
    let hr = call.provider(OP_BEGIN, block, 0, std::ptr::null_mut());
    if hr < 0 {
        complete_call(call, block, hr, 0);
    }
    S_OK
}

enum Registration {
    Provider(Provider),
    HostStatus,
}

fn register(
    block: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    registration: Registration,
) -> Result<Arc<Call>, HRESULT> {
    if block.is_null() {
        return Err(E_INVALIDARG);
    }
    match registration {
        Registration::Provider(provider) => {
            // Pin `Arc<Queue>` at `XAsyncBegin` time before any other thread can close
            // the queue handle (`#5490`). Stored in `CallState` and taken on
            // publication so canceled `AsyncWork(Arc<Call>)` tasks never cycle back
            // to `Queue` (`#4913`).
            // SAFETY: caller passes a valid initialized `AsyncBlock`.
            let pinned_queue = queue(unsafe { (*block).queue });
            let call = Arc::new(Call {
                provider,
                context: context as usize,
                identity: identity as usize,
                state: Mutex::new(CallState {
                    queue: pinned_queue,
                    ..CallState::default()
                }),
                finished: Condvar::new(),
            });
            loop {
                let abandoned = {
                    let mut calls = lock(&CALLS);
                    if let Some(left) = calls.get(&(block as usize)) {
                        // Calls are filed by block address, and one that succeeded stays
                        // filed until its result is taken. A title that never takes it and
                        // frees the block may get the same address for its next one, which
                        // it zeroes as every new block must be; the block of a result left
                        // behind never reads zero (it holds the result's size). So this is
                        // a new block, and the call left behind ends here.
                        let state = lock(&left.state);
                        let can_reclaim =
                            state.result.is_some() && !state.taking_result && zeroed(block);
                        drop(state);
                        if !can_reclaim {
                            return Err(E_INVALIDARG);
                        }
                        calls.remove(&(block as usize))
                    } else {
                        let (status, size) = words(block);
                        size.store(0, Ordering::Release);
                        status.store(E_PENDING as u32 as usize, Ordering::Release);
                        calls.insert(block as usize, call.clone());
                        None
                    }
                };
                if let Some(left) = abandoned {
                    // Run `OP_CLEANUP` outside all locks so providers may re-enter `XAsync*`.
                    left.provider(OP_CLEANUP, block, 0, std::ptr::null_mut());
                } else {
                    break;
                }
            }
            Ok(call)
        }
        Registration::HostStatus => {
            extern "system" fn noop(_: u32, _: *const ProviderData) -> HRESULT {
                S_OK
            }
            let mut calls = lock(&CALLS);
            let std::collections::hash_map::Entry::Vacant(slot) = calls.entry(block as usize)
            else {
                return Err(E_INVALIDARG);
            };
            // Reserve before publishing the call to cancellation or waiters.
            // Admission can hold the save order lock: refusal must leave the
            // block untouched and must never call title code inline.
            // SAFETY: the title supplies a live block and handle at entry.
            let (handle, routine) = unsafe { ((*block).queue, (*block).callback) };
            let q = queue(handle).ok_or(E_INVALIDARG)?;
            let work = q.accounting.try_acquire_work().ok_or(E_ABORT)?;
            let state = CallState {
                pending: Some(PendingCompletion {
                    queue: q,
                    routine,
                    work,
                }),
                ..CallState::default()
            };
            let call = Arc::new(Call {
                provider: noop,
                context: context as usize,
                identity: identity as usize,
                state: Mutex::new(state),
                finished: Condvar::new(),
            });
            let (status, size) = words(block);
            size.store(0, Ordering::Release);
            status.store(E_PENDING as u32 as usize, Ordering::Release);
            slot.insert(call.clone());
            Ok(call)
        }
    }
}

/// Capture the exact call at registration for a status-only host operation.
/// Cancellation can already have freed or recycled the block by dispatch.
/// Publish against this call before returning any reentrant delivery work.
/// A late finish after cancellation does nothing, even after block reuse.
pub(super) fn pending_status(
    block: *mut AsyncBlock,
    identity: *const c_void,
) -> Result<impl FnOnce(HRESULT) -> Option<Background> + Send + 'static, HRESULT> {
    let call = register(
        block,
        std::ptr::null_mut(),
        identity,
        Registration::HostStatus,
    )?;
    let address = block as usize;
    Ok(move |hr| -> Option<Background> {
        let mut completion = publish_call(call, address as *mut AsyncBlock, hr, 0)?;
        if completion.routine.is_none() {
            // No completion port to submit to. Only termination might need
            // a worker, so ordinary status-only saves stay allocation-free here.
            return completion.work.as_mut()?.release();
        }
        Some(Box::new(move || completion.deliver()))
    })
}

/// Queues the provider's `DoWork` on the block's work port. The work
/// belongs to the call that scheduled it: when it runs, that call may be
/// over and the block may hold another.
pub fn XAsyncSchedule(block: *mut AsyncBlock, delay_ms: u32) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    let Some(call) = call(block) else {
        return E_INVALIDARG;
    };
    let Some(queue) = lock(&call.state)
        .queue
        .clone()
        // SAFETY: a block in flight is valid.
        .or_else(|| queue(unsafe { (*block).queue }))
    else {
        return E_INVALIDARG;
    };
    let task = Task {
        context: block as usize,
        callback: TaskCallback::AsyncWork(call),
    };
    queue.submit(WORK, delay_ms, task)
}

/// Records the result (the first one wins), wakes waiters and queues the
/// completion routine on the block's completion port.
pub fn XAsyncComplete(block: *mut AsyncBlock, result: HRESULT, required_size: usize) {
    if let Some(call) = call(block) {
        complete_call(call, block, result, required_size);
    }
}

/// Like [`XAsyncComplete`], but only completes the call if `block` still
/// refers to the exact `expected_context` (guards against a worker finishing
/// after cancel + block reuse at the same address).
fn complete_with_context(
    block: *mut AsyncBlock,
    expected_context: usize,
    result: HRESULT,
    required_size: usize,
) {
    let Some(call) = call(block) else { return };
    if call.context != expected_context {
        return;
    }
    complete_call(call, block, result, required_size);
}

/// [`XAsyncComplete`] for `call`, which is or was in flight on `block`. Our
/// own completions name the call they belong to, not the block: if the
/// provider already completed it, the title may have begun another call on
/// the block, which a second complete by block would end.
fn complete_call(call: Arc<Call>, block: *mut AsyncBlock, result: HRESULT, required_size: usize) {
    if let Some(completion) = publish_call(call, block, result, required_size) {
        completion.deliver();
    }
}

struct Completion {
    address: usize,
    queue: Option<Arc<Queue>>,
    routine: Option<CompletionRoutine>,
    work: Option<WorkGuard>,
}

impl Completion {
    fn deliver(self) {
        if let Some(routine) = self.routine {
            let block = self.address as *mut AsyncBlock;
            let task = Task::completion(block, routine);
            // Cleanup may have closed the caller's last handle. Keep our
            // reference through the inline callback on queue refusal.
            if self
                .queue
                .as_ref()
                .is_none_or(|q| q.submit(COMPLETION, 0, task) != S_OK)
            {
                routine(block);
            }
        }
        // A queued callback now has its own WorkGuard. If termination raced
        // submission, the inline fallback has returned before we unblock it.
        drop(self.work);
    }
}

fn publish_call(
    call: Arc<Call>,
    block: *mut AsyncBlock,
    result: HRESULT,
    required_size: usize,
) -> Option<Completion> {
    if result == E_PENDING {
        return None;
    }
    let (pending, pinned_queue) = {
        let mut state = lock(&call.state);
        if state.completing {
            return None;
        }
        state.completing = true;
        // Only the winner owns these reservations. Taking `state.queue` here
        // also breaks any `Queue -> Port -> AsyncWork(Arc<Call>) -> Queue`
        // cycle once the call finishes or is canceled (`#4913`).
        (state.pending.take(), state.queue.take())
    };
    // Snapshot completion routine and pinned queue BEFORE running `OP_CLEANUP`
    // or publishing status: once status is set, a polling thread may free or
    // reuse `block` and close its queue handle (`#5490`).
    let (completion_queue, routine, pending_work) = match pending {
        Some(pending) => (Some(pending.queue), pending.routine, Some(pending.work)),
        // SAFETY: an ordinary provider's block is live until publication;
        // status stays `E_PENDING` until published below.
        None => unsafe {
            let routine = (*block).callback;
            let q = routine.and_then(|_| pinned_queue.or_else(|| queue((*block).queue)));
            (q, routine, None)
        },
    };
    let (status, size) = words(block);
    let release_now = result < 0 || required_size == 0;
    if release_now {
        // Run cleanup outside both `CALLS` and `call.state` so re-entrant
        // provider calls cannot deadlock, while `block` remains valid and
        // `XAsyncGetStatus(_, true)` keeps waiting until publication (`#2287`).
        call.provider(OP_CLEANUP, block, 0, std::ptr::null_mut());
    }
    {
        // Hold `CALLS` across removal and `status.store` so no concurrent
        // `XAsyncGetStatus(block, true)` can miss `block` in `CALLS` while
        // `status(block)` is still `E_PENDING`, and removal precedes
        // `status.store` so a caller seeing the terminal status can reuse
        // `block` immediately (`#2287`).
        let mut calls = lock(&CALLS);
        let mut state = lock(&call.state);
        if release_now
            && calls
                .get(&(block as usize))
                .is_some_and(|cur| Arc::ptr_eq(cur, &call))
        {
            calls.remove(&(block as usize));
        }
        size.store(required_size, Ordering::Release);
        status.store(result as u32 as usize, Ordering::Release);
        state.result = Some(result);
        call.finished.notify_all();
    }
    Some(Completion {
        address: block as usize,
        queue: completion_queue,
        routine,
        work: pending_work,
    })
}

pub fn XAsyncGetStatus(block: *mut AsyncBlock, wait: bool) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    if wait && let Some(call) = call(block) {
        let state = lock(&call.state);
        let state = call
            .finished
            .wait_while(state, |s| s.result.is_none())
            .unwrap_or_else(|e| e.into_inner());
        return state.result.expect("finished async call has a result");
    }
    status(block)
}

pub fn XAsyncGetResultSize(block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    if block.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let hr = status(block);
    // Any nonnegative completion carries a result, not just S_OK: S_FALSE
    // is a success code too and a provider may return data with it.
    if hr >= 0 {
        // SAFETY: checked non-null.
        unsafe { out.write(words(block).1.load(Ordering::Acquire)) };
    }
    hr
}

/// Asks the provider to cancel; the call fails with `E_ABORT` unless the
/// provider completed it first. A completed call is left alone.
pub fn XAsyncCancel(block: *mut AsyncBlock) {
    if let Some(call) = call(block) {
        if lock(&call.state).completing {
            return;
        }
        call.provider(OP_CANCEL, block, 0, std::ptr::null_mut());
        complete_call(call, block, E_ABORT, 0);
    }
}

/// Has the provider write the result into `buffer`, then ends the call.
pub fn XAsyncGetResult(
    block: *mut AsyncBlock,
    identity: *const c_void,
    buffer_size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    let hr = status(block);
    let size = words(block).1.load(Ordering::Acquire);
    if hr < 0 || size == 0 {
        if hr >= 0 && !used.is_null() {
            // SAFETY: checked non-null.
            unsafe { used.write(0) };
        }
        return hr;
    }
    let Some(call) = call(block) else {
        return E_ILLEGAL_METHOD_CALL;
    };
    if call.identity != identity as usize {
        return E_INVALIDARG;
    }
    if buffer_size < size || buffer.is_null() {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    {
        let mut state = lock(&call.state);
        if state.taking_result {
            return E_ILLEGAL_METHOD_CALL;
        }
        state.taking_result = true;
    }
    let hr = call.provider(OP_GET_RESULT, block, buffer_size, buffer);
    if !used.is_null() {
        // SAFETY: checked non-null.
        unsafe { used.write(size) };
    }
    call.provider(OP_CLEANUP, block, 0, std::ptr::null_mut());
    let mut calls = lock(&CALLS);
    if calls
        .get(&(block as usize))
        .is_some_and(|cur| Arc::ptr_eq(cur, &call))
    {
        calls.remove(&(block as usize));
    }
    hr
}

/// Starts a call on `block` that is already over: it completes with `hr`
/// and no result data, through the block's completion port as usual.
pub fn finished(block: *mut AsyncBlock, identity: *const c_void, hr: HRESULT) -> HRESULT {
    finished_with(
        block,
        identity,
        if hr < 0 { Err(hr) } else { Ok(Vec::new()) },
    )
}

/// Like [`finished`], with the bytes `XAsyncGetResult` hands out for
/// `identity` (an error has none).
pub fn finished_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    result: Result<Vec<u8>, HRESULT>,
) -> HRESULT {
    type Data = Result<Vec<u8>, HRESULT>;
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; the context is the
        // boxed result until cleanup frees it.
        let data = unsafe { &*data };
        let result = data.context.cast::<Data>();
        match op {
            // SAFETY: boxed in `finished_with`; nothing runs after cleanup.
            OP_CLEANUP => drop(unsafe { Box::from_raw(result) }),
            OP_BEGIN => {
                // SAFETY: as above. Copied out: completing may clean up.
                let (hr, len) = match unsafe { &*result } {
                    Ok(bytes) => (S_OK, bytes.len()),
                    Err(hr) => (*hr, 0),
                };
                XAsyncComplete(data.block, hr, len);
            }
            // SAFETY: as above; the runtime checked the buffer's size.
            OP_GET_RESULT => unsafe {
                if let Ok(bytes) = &*result {
                    data.buffer
                        .cast::<u8>()
                        .copy_from(bytes.as_ptr(), bytes.len());
                }
            },
            _ => {}
        }
        S_OK
    }
    let context = Box::into_raw(Box::new(result));
    let hr = XAsyncBegin(
        block,
        context.cast(),
        identity,
        std::ptr::null(),
        Some(provider),
    );
    if hr < 0 {
        // Refused before the call existed, so no cleanup will come.
        // SAFETY: still ours.
        drop(unsafe { Box::from_raw(context) });
    }
    hr
}

/// Like [`finished_with`], but the result comes from `work`, run on a
/// thread of ours; the call stays pending until it returns (a dialog, say).
pub fn pending_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    work: impl FnOnce() -> Result<Vec<u8>, HRESULT> + Send + 'static,
) -> HRESULT {
    type WorkFn = Box<dyn FnOnce() -> Result<Vec<u8>, HRESULT> + Send>;
    struct PendingData {
        inner: Mutex<(Option<WorkFn>, Vec<u8>)>,
        cleaned: AtomicBool,
    }
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; the context is an
        // `Arc<PendingData>` reference owned by the call until `OP_CLEANUP`.
        let data = unsafe { &*data };
        let state = data.context.cast::<PendingData>();
        match op {
            OP_CLEANUP => {
                // SAFETY: owned `Arc` reference from `pending_with`.
                let arc = unsafe { Arc::from_raw(state) };
                arc.cleaned.store(true, Ordering::Release);
            }
            OP_BEGIN => {
                // SAFETY: `state` is alive while `OP_BEGIN` runs; increment
                // before handing an owned `Arc` to the worker thread so
                // cancellation (`OP_CLEANUP`) cannot free it underneath us.
                let worker_state = unsafe {
                    Arc::increment_strong_count(state);
                    Arc::from_raw(state)
                };
                let work = worker_state
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .0
                    .take();
                let (block, context) = (data.block as usize, Arc::as_ptr(&worker_state) as usize);
                std::thread::spawn(move || {
                    super::kernel::title_thread();
                    let result = work.map_or(Err(E_ABORT), |work| work());
                    if worker_state.cleaned.load(Ordering::Acquire) {
                        return;
                    }
                    let (hr, len) = match &result {
                        Ok(bytes) => (S_OK, bytes.len()),
                        Err(hr) => (*hr, 0),
                    };
                    if let Ok(bytes) = result {
                        worker_state
                            .inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .1 = bytes;
                    }
                    // `worker_state` stays alive across `complete_with_context`,
                    // so `context` cannot alias a newer call at the same `block`.
                    complete_with_context(block as *mut AsyncBlock, context, hr, len);
                });
            }
            // SAFETY: as above; the runtime checked the buffer's size.
            OP_GET_RESULT => unsafe {
                let inner = (*state).inner.lock().unwrap_or_else(|e| e.into_inner());
                data.buffer
                    .cast::<u8>()
                    .copy_from(inner.1.as_ptr(), inner.1.len());
            },
            _ => {}
        }
        S_OK
    }
    let state = Arc::new(PendingData {
        inner: Mutex::new((Some(Box::new(work)), Vec::new())),
        cleaned: AtomicBool::new(false),
    });
    let context = Arc::into_raw(state);
    let hr = XAsyncBegin(
        block,
        context.cast_mut().cast(),
        identity,
        std::ptr::null(),
        Some(provider),
    );
    if hr < 0 {
        // SAFETY: refused before the call existed; still ours.
        drop(unsafe { Arc::from_raw(context) });
    }
    hr
}

/// The result of a call begun with [`finished_with`] for `identity`, as a
/// `T` written through `out`.
pub fn result<T>(block: *mut AsyncBlock, identity: *const c_void, out: *mut T) -> HRESULT {
    XAsyncGetResult(
        block,
        identity,
        size_of::<T>(),
        out.cast(),
        std::ptr::null_mut(),
    )
}

/// Plain data with no uninitialized padding bytes, safe to view as `&[u8]`
/// for [`bytes`].
///
/// # Safety
/// Every byte within `size_of::<Self>()` must always be initialized for every
/// valid value of `Self` (no implicit struct/enum padding).
pub unsafe trait FlatBytes: Copy {}

macro_rules! impl_flat_bytes {
    ($($t:ty),+ $(,)?) => {
        $(
            // SAFETY: primitive integer types have no padding bytes.
            unsafe impl FlatBytes for $t {}
        )+
    };
}
impl_flat_bytes!(u8, i8, u16, i16, u32, i32, u64, i64, usize, isize);

// SAFETY: thin raw pointers have no padding bytes.
unsafe impl<T> FlatBytes for *const T {}
// SAFETY: thin raw pointers have no padding bytes.
unsafe impl<T> FlatBytes for *mut T {}

/// The bytes of a value, for [`finished_with`].
pub fn bytes<T: FlatBytes>(value: T) -> Vec<u8> {
    // SAFETY: `FlatBytes` guarantees every byte in `0..size_of::<T>()` is initialized.
    unsafe { std::slice::from_raw_parts((&raw const value).cast::<u8>(), size_of::<T>()) }.to_vec()
}

type Work = extern "system" fn(*mut AsyncBlock) -> HRESULT;

/// Runs `work` on the block's work port as an async call of its own; its
/// return value is the call's result.
pub fn XAsyncRun(block: *mut AsyncBlock, work: Option<Work>) -> HRESULT {
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                // SAFETY: the context is the `Work` given to `XAsyncRun`.
                let work = unsafe { std::mem::transmute::<*mut c_void, Work>(data.context) };
                work(data.block)
            }
            _ => S_OK,
        }
    }
    let Some(work) = work else {
        return E_INVALIDARG;
    };
    let identity = XAsyncRun as *const c_void;
    XAsyncBegin(
        block,
        work as *mut c_void,
        identity,
        std::ptr::null(),
        Some(provider),
    )
}

// The object `QueryApiImpl` returns. Each method takes the object first,
// then the API's arguments; slot offsets as titles call them.

pub static OBJECT: Object = Object::new("task queue", &VTABLE);

/// Its interface id is the provider's.
pub const INTERFACES: &[Interface] = &[(PROVIDER, PROVIDER, &OBJECT)];

type This = *const Object;
extern "system" fn m_get_status(_: This, b: *mut AsyncBlock, wait: u8) -> HRESULT {
    XAsyncGetStatus(b, wait != 0)
}
extern "system" fn m_get_result_size(_: This, b: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    XAsyncGetResultSize(b, out)
}
extern "system" fn m_cancel(_: This, b: *mut AsyncBlock) {
    XAsyncCancel(b)
}
extern "system" fn m_run(_: This, b: *mut AsyncBlock, work: Option<Work>) -> HRESULT {
    XAsyncRun(b, work)
}
extern "system" fn m_begin(
    _: This,
    b: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    name: *const u8,
    provider: Option<Provider>,
) -> HRESULT {
    XAsyncBegin(b, context, identity, name, provider)
}
extern "system" fn m_schedule(_: This, b: *mut AsyncBlock, delay: u32) -> HRESULT {
    XAsyncSchedule(b, delay)
}
extern "system" fn m_complete(_: This, b: *mut AsyncBlock, hr: HRESULT, size: usize) {
    XAsyncComplete(b, hr, size)
}
extern "system" fn m_get_result(
    _: This,
    b: *mut AsyncBlock,
    identity: *const c_void,
    size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    XAsyncGetResult(b, identity, size, buffer, used)
}
extern "system" fn m_create(
    _: This,
    work: u32,
    completion: u32,
    out: *mut *const Queue,
) -> HRESULT {
    XTaskQueueCreate(work, completion, out)
}
extern "system" fn m_create_composite(
    _: This,
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    XTaskQueueCreateComposite(work, completion, out)
}
extern "system" fn m_get_port(
    _: This,
    q: *const Queue,
    port: u32,
    out: *mut *const c_void,
) -> HRESULT {
    XTaskQueueGetPort(q, port, out)
}
extern "system" fn m_duplicate(_: This, q: *const Queue, out: *mut *const Queue) -> HRESULT {
    XTaskQueueDuplicateHandle(q, out)
}
extern "system" fn m_dispatch(_: This, q: *const Queue, port: u32, timeout: u32) -> bool {
    XTaskQueueDispatch(q, port, timeout)
}
extern "system" fn m_close(_: This, q: *const Queue) {
    XTaskQueueCloseHandle(q)
}
extern "system" fn m_submit(
    _: This,
    q: *const Queue,
    port: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    XTaskQueueSubmitDelayedCallback(q, port, 0, context, callback)
}
extern "system" fn m_submit_delayed(
    _: This,
    q: *const Queue,
    port: u32,
    delay: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    XTaskQueueSubmitDelayedCallback(q, port, delay, context, callback)
}
extern "system" fn m_terminate(
    _: This,
    q: *const Queue,
    wait: u8,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    XTaskQueueTerminate(q, wait != 0, context, callback)
}
extern "system" fn m_register_monitor(
    _: This,
    q: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    XTaskQueueRegisterMonitor(q, context, callback, token)
}
extern "system" fn m_unregister_monitor(_: This, q: *const Queue, token: u64) {
    XTaskQueueUnregisterMonitor(q, token)
}
extern "system" fn m_get_process_queue(_: This, out: *mut *const Queue) -> bool {
    XTaskQueueGetCurrentProcessTaskQueue(out)
}
extern "system" fn m_set_process_queue(_: This, q: *const Queue) {
    XTaskQueueSetCurrentProcessTaskQueue(q)
}
/// The runtime's debug check that the caller is not a time-critical thread,
/// which every runtime call in a title makes first.
extern "system" fn m_check_thread(_: This) {}

static VTABLE: Methods<31> = Methods([
    missing::<0> as *const (),         // 0x00 QueryInterface
    add_ref as *const (),              // 0x08 AddRef
    add_ref as *const (),              // 0x10 Release: the object is static
    m_get_status as *const (),         // 0x18
    m_get_result_size as *const (),    // 0x20
    m_cancel as *const (),             // 0x28
    m_run as *const (),                // 0x30
    m_begin as *const (),              // 0x38
    missing::<8> as *const (),         // 0x40
    m_schedule as *const (),           // 0x48
    m_complete as *const (),           // 0x50
    m_get_result as *const (),         // 0x58
    m_create as *const (),             // 0x60
    m_create_composite as *const (),   // 0x68
    m_get_port as *const (),           // 0x70
    m_duplicate as *const (),          // 0x78
    m_dispatch as *const (),           // 0x80
    m_close as *const (),              // 0x88
    m_submit as *const (),             // 0x90
    m_submit_delayed as *const (),     // 0x98
    missing::<20> as *const (),        // 0xa0 register a wait handle
    missing::<21> as *const (),        // 0xa8 unregister it
    m_terminate as *const (),          // 0xb0
    m_register_monitor as *const (),   // 0xb8
    m_unregister_monitor as *const (), // 0xc0
    m_get_process_queue as *const (),  // 0xc8
    m_set_process_queue as *const (),  // 0xd0
    missing::<27> as *const (),        // 0xd8 thread time-sensitivity
    missing::<28> as *const (),        // 0xe0
    m_check_thread as *const (),       // 0xe8
    missing::<30> as *const (),        // 0xf0
]);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicU32;

    fn slot<F: Copy>(offset: usize) -> F {
        crate::modules::xgameruntime::method(&OBJECT, offset)
    }

    static RAN: AtomicU32 = AtomicU32::new(0);
    extern "system" fn count(context: *mut c_void, canceled: bool) {
        RAN.fetch_add(
            if canceled { 100 } else { context as u32 },
            Ordering::SeqCst,
        );
    }

    #[test]
    fn manual_ports_run_callbacks_when_dispatched() {
        type Create = extern "system" fn(This, u32, u32, *mut *const Queue) -> HRESULT;
        type Submit = extern "system" fn(This, *const Queue, u32, *mut c_void, Callback) -> HRESULT;
        type Dispatch = extern "system" fn(This, *const Queue, u32, u32) -> bool;
        type Close = extern "system" fn(This, *const Queue);
        let this: This = &OBJECT;
        let mut q = std::ptr::null();
        assert_eq!(slot::<Create>(0x60)(this, 0, 0, &mut q), S_OK);
        assert_eq!(
            slot::<Submit>(0x90)(this, q, COMPLETION, 5 as *mut c_void, count),
            S_OK
        );
        assert_eq!(RAN.load(Ordering::SeqCst), 0, "manual: nothing runs yet");
        assert!(
            !slot::<Dispatch>(0x80)(this, q, WORK, 0),
            "work port is empty"
        );
        assert!(slot::<Dispatch>(0x80)(this, q, COMPLETION, 0));
        assert_eq!(RAN.load(Ordering::SeqCst), 5);
        assert!(!slot::<Dispatch>(0x80)(this, q, COMPLETION, 0));
        slot::<Close>(0x88)(this, q);
    }

    /// A provider that schedules its work and returns a u64 result.
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                XAsyncComplete(data.block, S_OK, 8);
                S_OK
            }
            OP_GET_RESULT => {
                // SAFETY: at least 8 bytes, checked by the runtime.
                unsafe { data.buffer.cast::<u64>().write(data.context as u64) };
                S_OK
            }
            _ => S_OK,
        }
    }

    static COMPLETED: AtomicU32 = AtomicU32::new(0);
    extern "system" fn completed(_: *mut AsyncBlock) {
        COMPLETED.fetch_add(1, Ordering::SeqCst);
    }

    /// A title that never takes a call's result and frees its block: the
    /// next block allocated at that address (zeroed, as a new block must
    /// be) begins a call like any other.
    #[test]
    fn a_new_block_where_a_result_was_left_begins_a_call() {
        static CLEANED: AtomicU32 = AtomicU32::new(0);
        /// Completes at once with one byte to fetch; counts its cleanups.
        extern "system" fn left(op: u32, data: *const ProviderData) -> HRESULT {
            match op {
                // SAFETY: the runtime passes valid provider data.
                OP_BEGIN => XAsyncComplete(unsafe { (*data).block }, S_OK, 1),
                OP_CLEANUP => drop(CLEANED.fetch_add(1, Ordering::SeqCst)),
                _ => {}
            }
            S_OK
        }
        /// Never completes by itself.
        extern "system" fn idle(_: u32, _: *const ProviderData) -> HRESULT {
            S_OK
        }
        let fresh = || AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let (none, identity) = (std::ptr::null_mut(), 0x1e as *const c_void);
        let begin = |block: &mut AsyncBlock, provider: Provider| {
            XAsyncBegin(block, none, identity, std::ptr::null(), Some(provider))
        };

        let mut block = fresh();
        assert_eq!(begin(&mut block, left), S_OK);
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        // The block as the call left it is still that call's.
        assert_eq!(begin(&mut block, left), E_INVALIDARG);
        assert_eq!(CLEANED.load(Ordering::SeqCst), 0);

        // Freed with its result never taken, and a new block in its place.
        block = fresh();
        assert_eq!(finished_with(&mut block, identity, Ok(vec![9])), S_OK);
        assert_eq!(CLEANED.load(Ordering::SeqCst), 1, "the call left behind");
        let mut value = 0u8;
        assert_eq!(result(&mut block, identity, &mut value), S_OK);
        assert_eq!(value, 9);
        assert!(call(&mut block).is_none());

        // A call still in flight keeps its address, whatever the block holds.
        let mut block = fresh();
        assert_eq!(begin(&mut block, idle), S_OK);
        block = fresh();
        assert_eq!(begin(&mut block, left), E_INVALIDARG);
        XAsyncComplete(&mut block, E_ABORT, 0);
        assert!(call(&mut block).is_none());
    }

    #[test]
    fn async_calls_complete_and_return_results() {
        let mut q = std::ptr::null();
        // Work on a thread pool, completion dispatched by hand.
        assert_eq!(XTaskQueueCreate(1, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: Some(completed),
            internal: [0; 4],
        };
        let identity = 0x1d as *const c_void;
        assert_eq!(
            XAsyncBegin(
                &mut block,
                42 as *mut c_void,
                identity,
                std::ptr::null(),
                Some(provider)
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, true), S_OK);
        let mut size = 0;
        assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_OK);
        assert_eq!(size, 8);
        assert_eq!(COMPLETED.load(Ordering::SeqCst), 0, "completion is manual");
        assert!(XTaskQueueDispatch(q, COMPLETION, INFINITE));
        assert_eq!(COMPLETED.load(Ordering::SeqCst), 1);

        let mut value = 0u64;
        let mut small = 0u32;
        let out = (&mut small as *mut u32).cast();
        assert_eq!(
            XAsyncGetResult(&mut block, identity, 4, out, std::ptr::null_mut()),
            E_NOT_SUFFICIENT_BUFFER
        );
        let out = (&mut value as *mut u64).cast();
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(&mut block, identity, 8, out, &mut used),
            S_OK
        );
        assert_eq!((value, used), (42, 8));
        assert!(call(&mut block).is_none(), "the call ends with its result");
        // Second fetch after completion fails cleanly.
        assert_eq!(
            XAsyncGetResult(&mut block, identity, 8, out, &mut used),
            E_ILLEGAL_METHOD_CALL
        );
        XTaskQueueCloseHandle(q);
    }

    /// What a test sees of a block that a title reuses: its completion
    /// routine begins the next call on the same block.
    #[derive(Default)]
    struct Reuse {
        completions: AtomicU32,
        next_begun: AtomicBool,
        next_worked: AtomicBool,
    }

    /// A block whose completion routine is [`begin_next`].
    fn reused_block(queue: *const Queue, reuse: &Reuse) -> AsyncBlock {
        AsyncBlock {
            queue,
            context: std::ptr::from_ref(reuse).cast_mut().cast(),
            callback: Some(begin_next),
            internal: [0; 4],
        }
    }

    /// Begins a call without an identity.
    fn begin(block: *mut AsyncBlock, context: *mut c_void, provider: Provider) -> HRESULT {
        let none = std::ptr::null();
        XAsyncBegin(block, context, none, none.cast(), Some(provider))
    }

    /// Begins the next call on the block the first time a call completes,
    /// as a title that keeps one block for repeated calls does.
    extern "system" fn begin_next(block: *mut AsyncBlock) {
        // SAFETY: the block is from `reused_block`, its `Reuse` still alive.
        let context = unsafe { (*block).context };
        // SAFETY: as above.
        let reuse = unsafe { &*context.cast::<Reuse>() };
        if reuse.completions.fetch_add(1, Ordering::SeqCst) == 0 {
            let hr = begin(block, context, next_call);
            reuse.next_begun.store(hr == S_OK, Ordering::SeqCst);
        }
    }

    /// The next call's provider: it never ends on its own, and notes being
    /// asked to work.
    extern "system" fn next_call(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; its context is
        // the test's `Reuse`.
        let reuse = unsafe { &*(*data).context.cast::<Reuse>() };
        if op == OP_DO_WORK {
            reuse.next_worked.store(true, Ordering::SeqCst);
            return E_PENDING;
        }
        S_OK
    }

    /// A provider that ends its call itself, in `DoWork` and on cancel, then
    /// returns `S_OK`, as providers do.
    extern "system" fn ends_itself(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let block = unsafe { (*data).block };
        match op {
            OP_DO_WORK => XAsyncComplete(block, S_OK, 0),
            OP_CANCEL => XAsyncComplete(block, E_ABORT, 0),
            _ => {}
        }
        S_OK
    }

    #[test]
    fn a_finished_calls_work_result_leaves_the_next_call_alone() {
        let mut q = std::ptr::null();
        // Work dispatched by hand; completion routines run where the call
        // completes, inside the provider's `DoWork`.
        assert_eq!(XTaskQueueCreate(0, 3, &mut q), S_OK);
        let reuse = Reuse::default();
        let mut block = reused_block(q, &reuse);
        assert_eq!(begin(&mut block, std::ptr::null_mut(), ends_itself), S_OK);
        assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert!(reuse.next_begun.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        assert_eq!(reuse.completions.load(Ordering::SeqCst), 1);

        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn a_canceled_call_leaves_the_next_call_alone() {
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 3, &mut q), S_OK);
        let reuse = Reuse::default();
        let mut block = reused_block(q, &reuse);
        assert_eq!(begin(&mut block, std::ptr::null_mut(), ends_itself), S_OK);
        assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
        // The provider ends the call on cancel, before its work has run.
        XAsyncCancel(&mut block);
        assert!(reuse.next_begun.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        // The canceled call's work is still queued; it runs nothing now.
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert!(!reuse.next_worked.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        assert_eq!(reuse.completions.load(Ordering::SeqCst), 1);

        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn a_nonnegative_completion_still_returns_its_payload() {
        const S_FALSE: HRESULT = 1;
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the runtime passes valid provider data.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => XAsyncSchedule(data.block, 0),
                OP_DO_WORK => {
                    XAsyncComplete(data.block, S_FALSE, 8);
                    S_OK
                }
                OP_GET_RESULT => {
                    // SAFETY: the caller checked eight bytes.
                    unsafe { data.buffer.cast::<u64>().write(0x1234) };
                    S_OK
                }
                _ => S_OK,
            }
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let identity = 0x77 as *const c_void;
        assert_eq!(
            XAsyncBegin(
                &mut block,
                std::ptr::null_mut(),
                identity,
                std::ptr::null(),
                Some(provider)
            ),
            S_OK
        );
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert_eq!(XAsyncGetStatus(&mut block, false), S_FALSE);
        let mut size = 0;
        assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_FALSE);
        assert_eq!(size, 8);
        let mut value = 0u64;
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(
                &mut block,
                identity,
                8,
                (&mut value as *mut u64).cast(),
                &mut used
            ),
            S_OK
        );
        assert_eq!((value, used), (0x1234, 8));
        assert!(
            call(&raw mut block).is_none(),
            "the call ends with its result"
        );
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn canceling_a_completed_call_leaves_it_alone() {
        static CANCELS: AtomicU32 = AtomicU32::new(0);
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the runtime passes valid provider data.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => {
                    XAsyncComplete(data.block, S_OK, 1);
                    S_OK
                }
                OP_CANCEL => {
                    CANCELS.fetch_add(1, Ordering::SeqCst);
                    S_OK
                }
                OP_GET_RESULT => {
                    // SAFETY: the runtime checked one byte.
                    unsafe { data.buffer.cast::<u8>().write(0x5a) };
                    S_OK
                }
                _ => S_OK,
            }
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let identity = 0x78 as *const c_void;
        assert_eq!(
            XAsyncBegin(
                &mut block,
                std::ptr::null_mut(),
                identity,
                std::ptr::null(),
                Some(provider),
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        XAsyncCancel(&mut block);
        assert_eq!(CANCELS.load(Ordering::SeqCst), 0);
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        let mut byte = 0u8;
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(
                &mut block,
                identity,
                1,
                (&mut byte as *mut u8).cast(),
                &mut used,
            ),
            S_OK
        );
        assert_eq!((byte, used), (0x5a, 1));
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn run_returns_the_work_result() {
        extern "system" fn work(_: *mut AsyncBlock) -> HRESULT {
            E_ABORT
        }
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        assert_eq!(
            slot::<extern "system" fn(This, *mut AsyncBlock, Option<Work>) -> HRESULT>(0x30)(
                &OBJECT,
                &mut block,
                Some(work)
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, true), E_ABORT);
    }

    #[test]
    fn pool_callbacks_may_wait_for_each_other() {
        static SECOND: AtomicBool = AtomicBool::new(false);
        static FIRST: AtomicBool = AtomicBool::new(false);
        extern "system" fn waits(_: *mut c_void, _: bool) {
            let start = std::time::Instant::now();
            while !SECOND.load(Ordering::SeqCst) && start.elapsed().as_secs() < 5 {
                std::thread::yield_now();
            }
            FIRST.store(SECOND.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        extern "system" fn releases(_: *mut c_void, _: bool) {
            SECOND.store(true, Ordering::SeqCst);
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let none = std::ptr::null_mut();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(waits)),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(releases)),
            S_OK
        );
        let start = std::time::Instant::now();
        while !FIRST.load(Ordering::SeqCst) && start.elapsed().as_secs() < 10 {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(FIRST.load(Ordering::SeqCst));
        XTaskQueueCloseHandle(q);
    }

    /// A dispatcher thread's loop, `while (XTaskQueueDispatch(queue, port,
    /// INFINITE));`, ends when its queue is terminated: nothing can be
    /// submitted to it any more, so nothing else would ever wake it.
    #[test]
    fn terminate_ends_a_waiting_dispatch() {
        static RAN: AtomicU32 = AtomicU32::new(0);
        extern "system" fn ran(_: *mut c_void, _: bool) {
            RAN.fetch_add(1, Ordering::SeqCst);
        }
        /// Dispatches `queue`'s work until a dispatch returns false, then
        /// says so.
        fn dispatcher(queue: *const Queue) -> std::sync::mpsc::Receiver<()> {
            let (done, ended) = std::sync::mpsc::channel();
            let queue = queue as usize;
            std::thread::spawn(move || {
                while XTaskQueueDispatch(queue as *const Queue, WORK, INFINITE) {}
                let _ = done.send(());
            });
            ended
        }
        let run_one = |queue, total| {
            let none = std::ptr::null_mut();
            assert_eq!(
                XTaskQueueSubmitDelayedCallback(queue, WORK, 0, none, Some(ran)),
                S_OK
            );
            for _ in 0..500 {
                if RAN.load(Ordering::SeqCst) == total {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("callback {total} did not run");
        };
        let (long, short) = (Duration::from_secs(5), Duration::from_millis(200));
        let none = std::ptr::null_mut();

        // Two queues on the same manual ports.
        let (mut a, mut b) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueCreate(0, 0, &mut a), S_OK);
        let (mut work, mut completion) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueGetPort(a, WORK, &mut work), S_OK);
        assert_eq!(XTaskQueueGetPort(a, COMPLETION, &mut completion), S_OK);
        assert_eq!(XTaskQueueCreateComposite(work, completion, &mut b), S_OK);

        let ended = dispatcher(a);
        run_one(a, 1);
        // The other queue's end is not this one's: the wait goes on and
        // still runs what comes in.
        assert_eq!(XTaskQueueTerminate(b, false, none, None), S_OK);
        assert!(
            ended.recv_timeout(short).is_err(),
            "ended with another queue"
        );
        run_one(a, 2);
        // Its own queue's end is.
        assert_eq!(XTaskQueueTerminate(a, false, none, None), S_OK);
        assert!(
            ended.recv_timeout(long).is_ok(),
            "still waiting on a terminated queue"
        );
        // And a dispatch that starts after the end returns at once.
        assert!(!XTaskQueueDispatch(a, WORK, INFINITE));
        XTaskQueueCloseHandle(a);
        XTaskQueueCloseHandle(b);
    }

    #[test]
    fn terminate_cancels_what_is_queued() {
        static TERMINATED: AtomicBool = AtomicBool::new(false);
        extern "system" fn terminated(_: *mut c_void) {
            TERMINATED.store(true, Ordering::SeqCst);
        }
        extern "system" fn note(context: *mut c_void, canceled: bool) {
            // SAFETY: the test passes a pointer to its flag.
            unsafe { *context.cast::<bool>() = canceled };
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut canceled = false;
        let flag = (&mut canceled as *mut bool).cast();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, flag, Some(note)),
            S_OK
        );
        assert_eq!(
            XTaskQueueTerminate(q, true, std::ptr::null_mut(), Some(terminated)),
            S_OK
        );
        assert!(canceled && TERMINATED.load(Ordering::SeqCst));
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, flag, Some(note)),
            E_ABORT
        );
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_cancels_delayed_callbacks() {
        static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        extern "system" fn delayed(_: *mut c_void, canceled: bool) {
            lock(&EVENTS).push(if canceled { "canceled" } else { "ran" });
        }
        extern "system" fn terminated(_: *mut c_void) {
            lock(&EVENTS).push("terminated");
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let none = std::ptr::null_mut();
        let hr = XTaskQueueSubmitDelayedCallback(q, WORK, 50, none, Some(delayed));
        assert_eq!(hr, S_OK);
        assert_eq!(XTaskQueueTerminate(q, true, none, Some(terminated)), S_OK);
        assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
        // Its delay passes without it running.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_wait_true_cancels_long_delayed_callback_before_termination_callback() {
        struct Ctx {
            events: Mutex<Vec<&'static str>>,
        }
        extern "system" fn delayed_cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: `Ctx` outlives `XTaskQueueTerminate(wait=true)`.
            let ctx = unsafe { &*ctx.cast::<Ctx>() };
            lock(&ctx.events).push(if canceled {
                "delayed_canceled"
            } else {
                "delayed_ran"
            });
        }
        extern "system" fn term_cb(ctx: *mut c_void) {
            // SAFETY: `Ctx` outlives `XTaskQueueTerminate(wait=true)`.
            let ctx = unsafe { &*ctx.cast::<Ctx>() };
            lock(&ctx.events).push("terminated");
        }

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let ctx = Box::new(Ctx {
            events: Mutex::new(Vec::new()),
        });
        let raw_ctx = (&*ctx as *const Ctx).cast_mut().cast();

        // A multi-second delay must be woken promptly on termination rather than
        // blocking for the full delay duration.
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 5_000, raw_ctx, Some(delayed_cb)),
            S_OK
        );
        let started = Instant::now();
        assert_eq!(XTaskQueueTerminate(q, true, raw_ctx, Some(term_cb)), S_OK);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "termination should wake delayed submissions promptly, took {:?}",
            started.elapsed()
        );
        assert_eq!(*lock(&ctx.events), vec!["delayed_canceled", "terminated"]);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, raw_ctx, Some(delayed_cb)),
            E_ABORT
        );
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_composite_queue_preserves_other_queues_tasks() {
        let (mut a, mut b) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueCreate(0, 0, &mut a), S_OK);
        let (mut work, mut comp) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueGetPort(a, WORK, &mut work), S_OK);
        assert_eq!(XTaskQueueGetPort(a, COMPLETION, &mut comp), S_OK);
        assert_eq!(XTaskQueueCreateComposite(work, comp, &mut b), S_OK);

        let a_ran = AtomicU32::new(0);
        let b_canceled = AtomicU32::new(0);
        extern "system" fn record(ctx: *mut c_void, canceled: bool) {
            // SAFETY: atomic counter lives on this test's stack.
            let atom = unsafe { &*ctx.cast::<AtomicU32>() };
            atom.fetch_add(if canceled { 10 } else { 1 }, Ordering::SeqCst);
        }
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                a,
                WORK,
                0,
                (&raw const a_ran).cast_mut().cast(),
                Some(record)
            ),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                b,
                WORK,
                0,
                (&raw const b_canceled).cast_mut().cast(),
                Some(record)
            ),
            S_OK
        );
        assert_eq!(XTaskQueueTerminate(b, true, std::ptr::null_mut(), None), S_OK);
        assert_eq!(b_canceled.load(Ordering::SeqCst), 10);
        assert_eq!(a_ran.load(Ordering::SeqCst), 0);
        assert!(XTaskQueueDispatch(a, WORK, 0));
        assert_eq!(a_ran.load(Ordering::SeqCst), 1);
        XTaskQueueCloseHandle(a);
        XTaskQueueCloseHandle(b);
    }

    #[test]
    fn get_status_wait_never_returns_e_pending_during_cleanup_window_and_allows_reuse() {
        struct CleanupGate {
            in_cleanup_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            saw_status_in_cleanup: AtomicUsize,
        }
        extern "system" fn gated_provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: valid provider data; context points to `CleanupGate` kept alive for the test.
            let data = unsafe { &*data };
            if op == OP_CLEANUP {
                let gate = unsafe { &*data.context.cast::<CleanupGate>() };
                let st = XAsyncGetStatus(data.block, false);
                gate.saw_status_in_cleanup
                    .store(st as u32 as usize, Ordering::Release);
                XAsyncComplete(data.block, E_INVALIDARG, 0);
                if let Some(tx) = lock(&gate.in_cleanup_tx).take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = lock(&gate.release_rx).take() {
                    let _ = rx.recv();
                }
            }
            S_OK
        }
        extern "system" fn noop_provider(_op: u32, _data: *const ProviderData) -> HRESULT {
            S_OK
        }

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        for terminal in [S_OK, E_ABORT] {
            let mut block = Box::new(AsyncBlock {
                queue: q,
                context: std::ptr::null_mut(),
                callback: None,
                internal: [0; 4],
            });
            let (in_cleanup_tx, in_cleanup_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let gate = Box::new(CleanupGate {
                in_cleanup_tx: Mutex::new(Some(in_cleanup_tx)),
                release_rx: Mutex::new(Some(release_rx)),
                saw_status_in_cleanup: AtomicUsize::new(0),
            });
            let raw_gate = (&*gate as *const CleanupGate).cast_mut().cast();

            assert_eq!(
                XAsyncBegin(
                    &mut *block,
                    raw_gate,
                    std::ptr::null(),
                    std::ptr::null(),
                    Some(gated_provider)
                ),
                S_OK
            );

            let block_addr = (&mut *block as *mut AsyncBlock) as usize;
            let completer = std::thread::spawn(move || {
                XAsyncComplete(block_addr as *mut AsyncBlock, terminal, 0);
            });
            in_cleanup_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                gate.saw_status_in_cleanup.load(Ordering::Acquire) as u32 as i32,
                E_PENDING,
                "status must stay E_PENDING while OP_CLEANUP runs"
            );
            assert_eq!(XAsyncGetStatus(&mut *block, false), E_PENDING);

            let (waiter_tx, waiter_rx) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let hr = XAsyncGetStatus(block_addr as *mut AsyncBlock, true);
                let _ = waiter_tx.send(hr);
            });
            assert!(
                waiter_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "XAsyncGetStatus(wait=true) must block during OP_CLEANUP instead of returning E_PENDING"
            );

            release_tx.send(()).unwrap();
            let got = waiter_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                got, terminal,
                "wait=true must observe exact terminal status"
            );
            waiter.join().unwrap();
            completer.join().unwrap();

            assert_eq!(
                XAsyncBegin(
                    &mut *block,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    Some(noop_provider)
                ),
                S_OK
            );
            XAsyncComplete(&mut *block, S_OK, 0);
            assert_eq!(XAsyncGetStatus(&mut *block, true), S_OK);
        }
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn get_status_wait_concurrent_stress_never_returns_e_pending() {
        extern "system" fn noop_provider(_op: u32, _data: *const ProviderData) -> HRESULT {
            S_OK
        }

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        for round in 0..128usize {
            let terminal = if round % 2 == 0 { S_OK } else { E_ABORT };
            let mut block = Box::new(AsyncBlock {
                queue: q,
                context: std::ptr::null_mut(),
                callback: None,
                internal: [0; 4],
            });
            assert_eq!(
                XAsyncBegin(
                    &mut *block,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    Some(noop_provider)
                ),
                S_OK
            );

            let block_addr = (&mut *block as *mut AsyncBlock) as usize;
            let barrier = Arc::new(Barrier::new(2));
            let b1 = Arc::clone(&barrier);
            let completer = std::thread::spawn(move || {
                b1.wait();
                XAsyncComplete(block_addr as *mut AsyncBlock, terminal, 0);
            });
            barrier.wait();
            let hr = XAsyncGetStatus(&mut *block, true);
            completer.join().unwrap();
            assert_eq!(
                hr, terminal,
                "round {round}: wait=true must never return E_PENDING"
            );
        }
        XTaskQueueCloseHandle(q);
    }

    /// `XTaskQueueUnregisterMonitor` must wait for any in-flight invocation of
    /// that monitor to return before returning itself, so the title can safely
    /// free the monitor's context immediately afterwards.
    #[test]
    fn unregister_monitor_waits_for_in_flight_callbacks() {
        struct State {
            entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            proceed: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            destroyed: AtomicBool,
            saw_destroyed: AtomicBool,
            calls: AtomicU32,
        }
        extern "system" fn monitor(context: *mut c_void, _: *const Queue, _: u32) {
            // SAFETY: the test keeps `State` alive until all threads join.
            let state = unsafe { &*context.cast::<State>() };
            state.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = lock(&state.entered).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = lock(&state.proceed).take() {
                let _ = rx.recv();
            }
            if state.destroyed.load(Ordering::SeqCst) {
                state.saw_destroyed.store(true, Ordering::SeqCst);
            }
        }
        extern "system" fn noop(_: *mut c_void, _: bool) {}

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let (tx_entered, rx_entered) = std::sync::mpsc::channel();
        let (tx_proceed, rx_proceed) = std::sync::mpsc::channel();
        let state = Box::new(State {
            entered: Mutex::new(Some(tx_entered)),
            proceed: Mutex::new(Some(rx_proceed)),
            destroyed: AtomicBool::new(false),
            saw_destroyed: AtomicBool::new(false),
            calls: AtomicU32::new(0),
        });
        let ctx = std::ptr::from_ref(state.as_ref()).cast_mut().cast();
        let mut token = 0u64;
        assert_eq!(
            XTaskQueueRegisterMonitor(q, ctx, Some(monitor), &mut token),
            S_OK
        );
        assert_ne!(token, 0);

        let q_addr = q as usize;
        let submitter = std::thread::spawn(move || {
            assert_eq!(
                XTaskQueueSubmitDelayedCallback(
                    q_addr as *const Queue,
                    WORK,
                    0,
                    std::ptr::null_mut(),
                    Some(noop)
                ),
                S_OK
            );
        });
        rx_entered
            .recv_timeout(Duration::from_secs(5))
            .expect("monitor must enter");

        let (tx_unreg, rx_unreg) = std::sync::mpsc::channel();
        let state_addr = ctx as usize;
        let unreg = std::thread::spawn(move || {
            XTaskQueueUnregisterMonitor(q_addr as *const Queue, token);
            // SAFETY: `state` outlives all threads in this test.
            unsafe { &*(state_addr as *const State) }
                .destroyed
                .store(true, Ordering::SeqCst);
            let _ = tx_unreg.send(());
        });

        let returned_early = rx_unreg.recv_timeout(Duration::from_millis(50)).is_ok();
        let _ = tx_proceed.send(());
        submitter.join().unwrap();
        if !returned_early {
            rx_unreg
                .recv_timeout(Duration::from_secs(5))
                .expect("unregister must return once the in-flight callback finishes");
        }
        unreg.join().unwrap();

        assert!(
            !returned_early && !state.saw_destroyed.load(Ordering::SeqCst),
            "XTaskQueueUnregisterMonitor returned before the in-flight monitor callback finished \
             (returned_early={returned_early}, saw_destroyed={})",
            state.saw_destroyed.load(Ordering::SeqCst)
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);

        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, std::ptr::null_mut(), Some(noop)),
            S_OK
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
        XTaskQueueCloseHandle(q);
    }

    /// Unregistering a sibling monitor while an earlier monitor is running must
    /// prevent the sibling from ever being invoked; reentrant self-unregister
    /// (including concurrent dual-thread self-unregister and external waiters)
    /// must neither deadlock nor release external waiters early.
    #[test]
    fn unregister_monitor_skips_unstarted_siblings_and_handles_reentrant_self_unregister() {
        extern "system" fn noop(_: *mut c_void, _: bool) {}

        struct SiblingState {
            m2_token: AtomicU64,
            m2_destroyed: AtomicBool,
            m2_calls: AtomicU32,
            m1_calls: AtomicU32,
            m1_token: AtomicU64,
        }
        extern "system" fn m1_cb(context: *mut c_void, queue: *const Queue, _: u32) {
            // SAFETY: `SiblingState` lives on the stack for the duration of Part 1.
            let state = unsafe { &*context.cast::<SiblingState>() };
            if state.m1_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                XTaskQueueUnregisterMonitor(queue, state.m2_token.load(Ordering::SeqCst));
                state.m2_destroyed.store(true, Ordering::SeqCst);
                type Unreg = extern "system" fn(This, *const Queue, u64);
                slot::<Unreg>(0xc0)(&OBJECT, queue, state.m1_token.load(Ordering::SeqCst));
                assert_eq!(
                    XTaskQueueSubmitDelayedCallback(
                        queue,
                        WORK,
                        0,
                        std::ptr::null_mut(),
                        Some(noop)
                    ),
                    S_OK
                );
            }
        }
        extern "system" fn m2_cb(context: *mut c_void, _: *const Queue, _: u32) {
            // SAFETY: `SiblingState` lives on the stack for the duration of Part 1.
            let state = unsafe { &*context.cast::<SiblingState>() };
            state.m2_calls.fetch_add(1, Ordering::SeqCst);
        }

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let state = SiblingState {
            m2_token: AtomicU64::new(0),
            m2_destroyed: AtomicBool::new(false),
            m2_calls: AtomicU32::new(0),
            m1_calls: AtomicU32::new(0),
            m1_token: AtomicU64::new(0),
        };
        let ctx = std::ptr::from_ref(&state).cast_mut().cast();
        let (mut tok1, mut tok2) = (0u64, 0u64);
        assert_eq!(
            XTaskQueueRegisterMonitor(q, ctx, Some(m1_cb), &mut tok1),
            S_OK
        );
        assert_eq!(
            XTaskQueueRegisterMonitor(q, ctx, Some(m2_cb), &mut tok2),
            S_OK
        );
        state.m1_token.store(tok1, Ordering::SeqCst);
        state.m2_token.store(tok2, Ordering::SeqCst);

        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, std::ptr::null_mut(), Some(noop)),
            S_OK
        );
        assert_eq!(state.m1_calls.load(Ordering::SeqCst), 1);
        assert!(state.m2_destroyed.load(Ordering::SeqCst));
        assert_eq!(
            state.m2_calls.load(Ordering::SeqCst),
            0,
            "unregistered sibling monitor must not run from a stale snapshot"
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, std::ptr::null_mut(), Some(noop)),
            S_OK
        );
        assert_eq!(state.m1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.m2_calls.load(Ordering::SeqCst), 0);
        XTaskQueueCloseHandle(q);

        struct DualState {
            token: AtomicU64,
            both_in: Barrier,
            allow_exit: Barrier,
            finished: AtomicU32,
            ext_saw_finished: AtomicU32,
        }
        extern "system" fn dual_cb(context: *mut c_void, queue: *const Queue, _: u32) {
            // SAFETY: `DualState` lives until all spawned threads join.
            let s = unsafe { &*context.cast::<DualState>() };
            s.both_in.wait();
            XTaskQueueUnregisterMonitor(queue, s.token.load(Ordering::SeqCst));
            s.allow_exit.wait();
            s.finished.fetch_add(1, Ordering::SeqCst);
        }

        let mut q2 = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q2), S_OK);
        let dual = DualState {
            token: AtomicU64::new(0),
            both_in: Barrier::new(3),
            allow_exit: Barrier::new(3),
            finished: AtomicU32::new(0),
            ext_saw_finished: AtomicU32::new(0),
        };
        let dual_ctx = std::ptr::from_ref(&dual).cast_mut().cast();
        let mut tok = 0u64;
        assert_eq!(
            XTaskQueueRegisterMonitor(q2, dual_ctx, Some(dual_cb), &mut tok),
            S_OK
        );
        dual.token.store(tok, Ordering::SeqCst);

        let q2_addr = q2 as usize;
        let dual_addr = dual_ctx as usize;
        let t1 = std::thread::spawn(move || {
            assert_eq!(
                XTaskQueueSubmitDelayedCallback(
                    q2_addr as *const Queue,
                    WORK,
                    0,
                    std::ptr::null_mut(),
                    Some(noop)
                ),
                S_OK
            );
        });
        let t2 = std::thread::spawn(move || {
            assert_eq!(
                XTaskQueueSubmitDelayedCallback(
                    q2_addr as *const Queue,
                    WORK,
                    0,
                    std::ptr::null_mut(),
                    Some(noop)
                ),
                S_OK
            );
        });

        dual.both_in.wait();
        let (tx_ext, rx_ext) = std::sync::mpsc::channel();
        let ext = std::thread::spawn(move || {
            XTaskQueueUnregisterMonitor(q2_addr as *const Queue, tok);
            // SAFETY: `dual` outlives all threads in Part 2.
            let s = unsafe { &*(dual_addr as *const DualState) };
            s.ext_saw_finished
                .store(s.finished.load(Ordering::SeqCst), Ordering::SeqCst);
            let _ = tx_ext.send(());
        });
        let ext_early = rx_ext.recv_timeout(Duration::from_millis(50)).is_ok();
        dual.allow_exit.wait();
        t1.join().unwrap();
        t2.join().unwrap();
        if !ext_early {
            rx_ext
                .recv_timeout(Duration::from_secs(5))
                .expect("external unregister must unblock after both callbacks return");
        }
        ext.join().unwrap();

        assert!(
            !ext_early,
            "external unregister returned while callbacks were still active"
        );
        assert_eq!(
            dual.ext_saw_finished.load(Ordering::SeqCst),
            2,
            "external unregister must observe both concurrent callbacks finished"
        );
        XTaskQueueCloseHandle(q2);
    }

    #[test]
    fn scheduled_work_discarded_with_its_queue_does_not_leak_its_call() {
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the runtime passes valid provider data.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => XAsyncSchedule(data.block, 0),
                _ => S_OK,
            }
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let block = Box::into_raw(Box::new(AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        }));
        assert_eq!(
            XAsyncBegin(
                block,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                Some(provider),
            ),
            S_OK
        );
        let weak = Arc::downgrade(&call(block).expect("the call is on the block"));
        XAsyncCancel(block);
        assert_eq!(XAsyncGetStatus(block, false), E_ABORT);
        assert!(
            weak.upgrade().is_some(),
            "the queued work still holds the call"
        );
        XTaskQueueCloseHandle(q);
        assert!(
            weak.upgrade().is_none(),
            "the discarded work leaked its call"
        );
        // SAFETY: from `Box::into_raw` above; nothing refers to the block now.
        drop(unsafe { Box::from_raw(block) });
    }

    #[test]
    fn pending_with_cancel_and_reuse_does_not_uaf_or_corrupt_second_call() {
        static ID_A: u8 = 0;
        static ID_B: u8 = 0;

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = Box::new(AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        });

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        assert_eq!(
            pending_with(&mut *block, (&raw const ID_A).cast(), move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                let _ = done_tx.send(());
                Ok(bytes(0xAAAA_AAAAu32))
            }),
            S_OK
        );
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Cancel first call and immediately reuse the same AsyncBlock address.
        XAsyncCancel(&mut *block);
        assert_eq!(XAsyncGetStatus(&mut *block, true), E_ABORT);

        let (b_release_tx, b_release_rx) = std::sync::mpsc::channel();
        assert_eq!(
            pending_with(&mut *block, (&raw const ID_B).cast(), move || {
                let _ = b_release_rx.recv();
                Ok(bytes(0xBBBB_BBBBu32))
            }),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut *block, false), E_PENDING);

        // Let the canceled first worker finish while the second call is pending.
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            XAsyncGetStatus(&mut *block, false),
            E_PENDING,
            "stale first worker must not complete the reused block"
        );

        b_release_tx.send(()).unwrap();
        assert_eq!(XAsyncGetStatus(&mut *block, true), S_OK);
        let mut out = 0u32;
        assert_eq!(result(&mut *block, (&raw const ID_B).cast(), &mut out), S_OK);
        assert_eq!(out, 0xBBBB_BBBBu32);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn pending_status_completes_and_ignores_late_publish_after_cancel_and_reuse() {
        static ID_1: u8 = 0;
        static ID_2: u8 = 0;

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = Box::new(AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        });

        let publish1 = pending_status(&mut *block, (&raw const ID_1).cast()).unwrap();
        assert_eq!(XAsyncGetStatus(&mut *block, false), E_PENDING);
        XAsyncCancel(&mut *block);
        assert_eq!(XAsyncGetStatus(&mut *block, true), E_ABORT);

        let publish2 = pending_status(&mut *block, (&raw const ID_2).cast()).unwrap();
        assert_eq!(XAsyncGetStatus(&mut *block, false), E_PENDING);
        assert!(publish1(S_OK).is_none());
        assert_eq!(XAsyncGetStatus(&mut *block, false), E_PENDING);

        if let Some(bg) = publish2(S_OK) {
            bg();
        }
        assert_eq!(XAsyncGetStatus(&mut *block, true), S_OK);
        XTaskQueueCloseHandle(q);
    }
}
