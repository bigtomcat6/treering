//! One cancellable worker path from blocking core work to a weak UI entity.
//!
//! [`Jobs`] is the cloneable shutdown owner. Every independently replaceable
//! operation owns a [`JobSlot`]; starting a replacement first invalidates the
//! old slot. The worker owns only `Send` inputs/outputs and a core
//! [`CancelToken`]; the UI receiver runs on GPUI's foreground executor and
//! delivers through the owner's weak handle.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::Duration;

use treering_core::exec::CancelToken;
use gpui::{Context, Task};

const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Failure outside the feature's own result type. Core/domain errors stay in
/// the caller's `T` (for example `Result<RepoGraph, String>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobError {
    /// The named OS worker could not be spawned.
    Spawn(String),
    /// The worker finished without sending a terminal value (normally a panic).
    Disconnected,
    /// The shared [`Jobs`] owner has shut down; no new work or delivery.
    Shutdown,
}

#[derive(Default)]
struct JobsInner {
    shutdown: bool,
    workers: Vec<(CancelToken, JoinHandle<()>)>,
}

/// Cloneable shutdown owner for every worker in one window/application.
#[derive(Clone, Default)]
pub struct Jobs {
    inner: Rc<RefCell<JobsInner>>,
}

impl Jobs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_shutdown(&self) -> bool {
        self.inner.borrow().shutdown
    }

    /// Whether every registered worker has finished. The receiver task may
    /// still have a terminal value queued for UI delivery.
    pub fn is_finished(&self) -> bool {
        self.inner
            .borrow()
            .workers
            .iter()
            .all(|(_, worker)| worker.is_finished())
    }

    /// Mark shutdown, forbid further starts/delivery, and signal every worker,
    /// including superseded workers whose handles have not finished yet.
    pub fn cancel(&self) {
        let tokens = {
            let mut inner = self.inner.borrow_mut();
            inner.shutdown = true;
            inner
                .workers
                .iter()
                .map(|(token, _)| token.clone())
                .collect::<Vec<_>>()
        };
        for token in tokens {
            token.cancel();
        }
    }

    /// Wait asynchronously for all registered workers to finish. Never joins on
    /// the UI thread and never holds a `RefCell` borrow across an await.
    pub async fn wait(&self) {
        loop {
            if self.is_finished() {
                return;
            }
            gpui::Timer::after(Duration::from_millis(10)).await;
        }
    }

    /// After GPUI's event loop has returned, drain and join every remaining
    /// worker. Linux can stop the loop before the async waiter finishes.
    pub fn join_after_exit(&self) {
        self.cancel();
        let workers = {
            let mut inner = self.inner.borrow_mut();
            std::mem::take(&mut inner.workers)
        };
        for (_, worker) in workers {
            let _ = worker.join();
        }
    }

    fn prune_finished(&self) {
        self.inner
            .borrow_mut()
            .workers
            .retain(|(_, worker)| !worker.is_finished());
    }

    fn register(&self, token: CancelToken, worker: JoinHandle<()>) {
        let mut inner = self.inner.borrow_mut();
        if inner.shutdown {
            token.cancel();
            drop(worker);
        } else {
            inner.workers.push((token, worker));
        }
    }
}

/// One replaceable operation. Drop invalidates it.
#[derive(Default)]
pub struct JobSlot {
    cancel: Option<CancelToken>,
    receiver: Option<Task<()>>,
}

impl JobSlot {
    /// Signal the current worker but keep its receiver task, allowing a current
    /// terminal result to arrive.
    pub fn request_cancel(&self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }

    /// Signal and drop the current receiver task. A late worker result is
    /// rejected by the now-dropped channel receiver.
    pub fn invalidate(&mut self) {
        self.request_cancel();
        self.cancel = None;
        self.receiver = None;
    }

    /// Start `work` on a named OS thread and deliver its result to `Owner` on
    /// the UI thread. A new job always invalidates the previous one first.
    pub fn start<Owner, T>(
        &mut self,
        jobs: &Jobs,
        cx: &mut Context<Owner>,
        work: impl FnOnce(CancelToken) -> T + Send + 'static,
        deliver: impl FnOnce(&mut Owner, Result<T, JobError>, &mut Context<Owner>) + 'static,
    ) where
        Owner: 'static,
        T: Send + 'static,
    {
        self.invalidate();
        let cancel = CancelToken::new();
        self.cancel = Some(cancel.clone());

        if jobs.is_shutdown() {
            self.receiver = Some(Self::deliver_later(
                cx,
                jobs.clone(),
                deliver,
                Err(JobError::Shutdown),
            ));
            return;
        }

        let (sender, receiver) = mpsc::channel();
        let worker_cancel = cancel.clone();
        let worker = std::thread::Builder::new()
            .name("treering-job".to_string())
            .spawn(move || {
                let _ = sender.send(work(worker_cancel));
            });

        match worker {
            Ok(worker) => {
                jobs.prune_finished();
                jobs.register(cancel, worker);
                self.receiver = Some(Self::receive(jobs.clone(), receiver, deliver, cx));
            }
            Err(error) => {
                self.receiver = Some(Self::deliver_later(
                    cx,
                    jobs.clone(),
                    deliver,
                    Err(JobError::Spawn(error.to_string())),
                ));
            }
        }
    }

    fn receive<T, Owner>(
        jobs: Jobs,
        receiver: Receiver<T>,
        deliver: impl FnOnce(&mut Owner, Result<T, JobError>, &mut Context<Owner>) + 'static,
        cx: &mut Context<Owner>,
    ) -> Task<()>
    where
        Owner: 'static,
        T: Send + 'static,
    {
        cx.spawn(async move |owner, cx| {
            loop {
                if jobs.is_shutdown() {
                    return;
                }
                match receiver.try_recv() {
                    Ok(value) => {
                        let _ = owner.update(cx, |owner, cx| deliver(owner, Ok(value), cx));
                        return;
                    }
                    Err(TryRecvError::Empty) => {
                        cx.background_executor().timer(POLL_INTERVAL).await;
                    }
                    Err(TryRecvError::Disconnected) => {
                        let _ = owner.update(cx, |owner, cx| {
                            deliver(owner, Err(JobError::Disconnected), cx)
                        });
                        return;
                    }
                }
            }
        })
    }

    /// Defer a launch failure until the owner/slot has been installed, then
    /// deliver it through the same weak UI path as a worker result. The
    /// returned task belongs in `self.receiver` so a replacement or
    /// invalidation drops it exactly like an in-flight worker result.
    fn deliver_later<T, Owner>(
        cx: &mut Context<Owner>,
        jobs: Jobs,
        deliver: impl FnOnce(&mut Owner, Result<T, JobError>, &mut Context<Owner>) + 'static,
        result: Result<T, JobError>,
    ) -> Task<()>
    where
        Owner: 'static,
        T: 'static,
    {
        let mut result = Some(result);
        cx.spawn(async move |owner, cx| {
            if jobs.is_shutdown() {
                return;
            }
            let Some(result) = result.take() else {
                return;
            };
            let _ = owner.update(cx, |owner, cx| deliver(owner, result, cx));
        })
    }
}

impl Drop for JobSlot {
    fn drop(&mut self) {
        self.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{IntoElement, Render, TestAppContext, div};
    use std::sync::mpsc;

    struct Probe {
        jobs: Jobs,
        slot: JobSlot,
        events: Vec<Result<Result<String, String>, JobError>>,
    }

    impl Render for Probe {
        fn render(&mut self, _window: &mut gpui::Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[gpui::test]
    fn current_core_error_reaches_the_owner_callback(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Probe {
            jobs: Jobs::default(),
            slot: JobSlot::default(),
            events: Vec::new(),
        });
        let (release_tx, release_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        view.update(cx, |probe, cx| {
            probe.slot.start(
                &probe.jobs,
                cx,
                move |_| {
                    started_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    Err::<String, String>("core failure".to_string())
                },
                |probe, result, _| probe.events.push(result),
            );
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker must start");
        release_tx.send(()).unwrap();
        // Wait for the OS worker to finish (and therefore enqueue its value)
        // before advancing the fake GPUI clock for the receiver task.
        for _ in 0..2_000 {
            if view.read_with(cx, |probe, _| probe.jobs.is_finished()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(view.read_with(cx, |probe, _| probe.jobs.is_finished()));

        for _ in 0..100 {
            if view.read_with(cx, |probe, _| !probe.events.is_empty()) {
                break;
            }
            cx.executor().advance_clock(POLL_INTERVAL);
            cx.run_until_parked();
        }
        assert_eq!(
            view.read_with(cx, |probe, _| probe.events.clone()),
            vec![Ok(Err("core failure".to_string()))]
        );
    }

    #[gpui::test]
    fn receiver_disconnect_reaches_the_owner_callback(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Probe {
            jobs: Jobs::default(),
            slot: JobSlot::default(),
            events: Vec::new(),
        });
        let (sender, receiver) = mpsc::channel::<Result<String, String>>();
        drop(sender);
        view.update(cx, |probe, cx| {
            let jobs = probe.jobs.clone();
            probe.slot.receiver = Some(JobSlot::receive(
                jobs,
                receiver,
                |probe, result, _| probe.events.push(result),
                cx,
            ));
        });

        for _ in 0..100 {
            if view.read_with(cx, |probe, _| !probe.events.is_empty()) {
                break;
            }
            cx.executor().advance_clock(POLL_INTERVAL);
            cx.run_until_parked();
        }
        assert_eq!(
            view.read_with(cx, |probe, _| probe.events.clone()),
            vec![Err(JobError::Disconnected)]
        );
    }

    #[gpui::test]
    fn deferred_launch_failure_reaches_the_installed_slot(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Probe {
            jobs: Jobs::default(),
            slot: JobSlot::default(),
            events: Vec::new(),
        });
        view.update(cx, |probe, cx| {
            probe.slot.receiver = Some(JobSlot::deliver_later(
                cx,
                probe.jobs.clone(),
                |probe, result, _| probe.events.push(result),
                Err::<Result<String, String>, JobError>(JobError::Spawn(
                    "fixture launch".into(),
                )),
            ));
        });

        for _ in 0..100 {
            if view.read_with(cx, |probe, _| !probe.events.is_empty()) {
                break;
            }
            cx.executor().advance_clock(POLL_INTERVAL);
            cx.run_until_parked();
        }
        assert_eq!(
            view.read_with(cx, |probe, _| probe.events.clone()),
            vec![Err(JobError::Spawn("fixture launch".into()))]
        );
    }

    #[gpui::test]
    fn invalidating_a_slot_drops_a_deferred_launch_failure(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Probe {
            jobs: Jobs::default(),
            slot: JobSlot::default(),
            events: Vec::new(),
        });
        view.update(cx, |probe, cx| {
            probe.slot.receiver = Some(JobSlot::deliver_later(
                cx,
                probe.jobs.clone(),
                |probe, result, _| probe.events.push(result),
                Err::<Result<String, String>, JobError>(JobError::Spawn(
                    "replaced launch".into(),
                )),
            ));
            // This is the same path a replacement `start` takes before it
            // installs a new receiver.
            probe.slot.invalidate();
        });

        for _ in 0..100 {
            cx.executor().advance_clock(POLL_INTERVAL);
            cx.run_until_parked();
        }
        assert!(
            view.read_with(cx, |probe, _| probe.events.is_empty()),
            "an invalidated slot must not deliver a deferred launch failure"
        );
    }
}
