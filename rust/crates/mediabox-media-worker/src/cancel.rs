//! Cooperative cancellation across synchronous request and async I/O boundaries.
use std::cell::RefCell;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
pub(crate) struct Cancel {
    stopped: Arc<AtomicBool>,
    parent: Option<Arc<Cancel>>,
    linked: Option<Arc<Cancel>>,
    /// Seconds since the epoch after which this is stopped: a caller's own
    /// deadline (`answerBy`), past which its work goes to nobody.
    deadline: Option<f64>,
    tasks: Arc<Tasks>,
}

#[derive(Default)]
struct Tasks {
    count: Mutex<usize>,
    changed: Condvar,
}

pub(crate) struct StopOnDrop(pub(crate) Cancel);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

pub(crate) struct Task(Arc<Tasks>);

impl Drop for Task {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap_or_else(|e| e.into_inner());
        *count -= 1;
        self.0.changed.notify_all();
    }
}

thread_local! {
    static CURRENT: RefCell<Cancel> = RefCell::new(Cancel::default());
}

impl Cancel {
    pub(crate) fn current() -> Self {
        CURRENT.with(|slot| slot.borrow().clone())
    }

    pub(crate) fn child(&self) -> Self {
        Self {
            stopped: Arc::default(),
            parent: Some(Arc::new(self.clone())),
            linked: None,
            deadline: None,
            tasks: Arc::clone(&self.tasks),
        }
    }

    /// A child stopped as this is, and also once `wall` seconds since the
    /// epoch have passed.
    pub(crate) fn until(&self, wall: f64) -> Self {
        let mut child = self.child();
        child.deadline = Some(wall);
        child
    }

    pub(crate) fn stop(&self) {
        let _count = self.tasks.count.lock().unwrap_or_else(|e| e.into_inner());
        self.stopped.store(true, Ordering::Release);
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
            || self.parent.as_ref().is_some_and(|parent| parent.stopped())
            || self.linked.as_ref().is_some_and(|linked| linked.stopped())
            || self.deadline.is_some_and(|wall| crate::body::wall() > wall)
    }

    pub(crate) fn linked(&self, other: &Cancel) -> Self {
        let mut child = self.child();
        child.linked = Some(Arc::new(other.clone()));
        child
    }

    pub(crate) fn root_id(&self) -> usize {
        Arc::as_ptr(&self.tasks) as usize
    }

    pub(crate) fn track(&self) -> std::io::Result<Task> {
        let mut count = self.tasks.count.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopped() {
            return Err(std::io::Error::other("worker stopping"));
        }
        *count += 1;
        Ok(Task(Arc::clone(&self.tasks)))
    }

    pub(crate) fn root(&self) -> Self {
        self.parent
            .as_ref()
            .map_or_else(|| self.clone(), |parent| parent.root())
    }

    /// Track threads which may outlive their synchronous caller.
    pub(crate) fn spawn(
        &self,
        builder: std::thread::Builder,
        work: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        let task = self.track()?;
        let cancel = self.clone();
        builder.spawn(move || {
            let _task = task;
            cancel.scope(work);
        })
    }

    pub(crate) fn wait_for_tasks(&self) {
        let count = self.tasks.count.lock().unwrap_or_else(|e| e.into_inner());
        drop(
            self.tasks
                .changed
                .wait_while(count, |count| *count != 0)
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    pub(crate) fn sleep(&self, duration: Duration) {
        let started = std::time::Instant::now();
        while !self.stopped() && started.elapsed() < duration {
            std::thread::sleep(
                Duration::from_millis(20).min(duration.saturating_sub(started.elapsed())),
            );
        }
    }

    pub(crate) fn scope<T>(&self, run: impl FnOnce() -> T) -> T {
        struct Restore(Option<Cancel>);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Some(previous) = self.0.take() {
                    CURRENT.with(|slot| *slot.borrow_mut() = previous);
                }
            }
        }
        let _restore = Restore(Some(CURRENT.with(|slot| slot.replace(self.clone()))));
        run()
    }

    pub(crate) async fn until_stopped(&self) {
        while !self.stopped() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(crate) async fn race<F: Future>(&self, future: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            () = self.until_stopped() => None,
            value = future => Some(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_and_linked_cancellation_are_scoped() {
        let root = Cancel::default();
        let child = root.child();
        let other = Cancel::default();
        let linked = child.linked(&other);
        other.stop();
        assert!(linked.stopped());
        assert!(!child.stopped());
        assert!(!root.stopped());
        let task = child.track().unwrap();
        root.stop();
        assert!(child.stopped());
        assert!(child.track().is_err());
        drop(task);
        root.wait_for_tasks();
    }
}
