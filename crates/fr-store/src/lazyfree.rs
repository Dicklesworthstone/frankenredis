//! Detached values have one owner. Only the event loop mutates the keyspace.
//! The worker gets no Store reference and never runs command or persistence code.

use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

// Bound the backlog even when clients produce garbage faster than we can drop it.
// Never block the event loop waiting for queue space.
const QUEUE_LIMIT: usize = 64;

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Stats {
    pub pending: usize,
    pub completed: usize,
    pub bytes: usize,
}

struct Job {
    objects: usize,
    bytes: usize,
    release: Box<dyn FnOnce() + Send>,
}

#[derive(Debug, Default)]
pub(super) struct LazyFree {
    worker: Option<(mpsc::SyncSender<Job>, JoinHandle<()>)>,
    stats: Arc<Mutex<Stats>>,
}

impl LazyFree {
    pub fn snapshot(&self) -> Stats {
        *self.stats.lock().expect("lazyfree stats")
    }

    pub fn reset_completed(&self) {
        self.stats.lock().expect("lazyfree stats").completed = 0;
    }

    fn start(&mut self) -> std::io::Result<()> {
        let (tx, rx) = mpsc::sync_channel::<Job>(QUEUE_LIMIT);
        let stats = Arc::clone(&self.stats);
        let handle = thread::Builder::new()
            .name("fr-lazyfree".into())
            .spawn(move || {
                for job in rx {
                    // Finish destruction before publishing completion. No lock is
                    // held over an allocator call, even for an entire database.
                    (job.release)();
                    let mut state = stats.lock().expect("lazyfree stats");
                    state.bytes -= job.bytes;
                    state.pending -= job.objects;
                    state.completed = state.completed.saturating_add(job.objects);
                }
            })?;
        self.worker = Some((tx, handle));
        Ok(())
    }

    pub fn defer<T: Send + 'static>(&mut self, value: T, objects: usize, bytes: usize) {
        if objects == 0 || (self.worker.is_none() && self.start().is_err()) {
            return; // No worker. The caller still owns the data and drops it inline.
        }
        let Some((tx, _)) = &self.worker else {
            return;
        };
        let job = Job {
            objects,
            bytes,
            release: Box::new(move || drop(value)),
        };
        let mut state = self.stats.lock().expect("lazyfree stats");
        // The worker needs this same lock to complete, so it cannot decrement
        // before publication. A failed send returns the actual owned value.
        match tx.try_send(job) {
            Ok(()) => {
                state.pending += objects;
                state.bytes += bytes;
            }
            Err(error) => {
                drop(state);
                drop(error);
            }
        }
    }

    /// Retire an idle thread before the runtime's single-threaded fork check.
    /// Returns `true` if a worker thread was actually joined so the caller can
    /// briefly wait for kernel `/proc/self/status` `Threads:` accounting to
    /// settle after `clear_child_tid` wakeup. If there is pending work, leave
    /// the guard to select its synchronous fallback.
    pub fn retire_if_idle(&mut self) -> bool {
        if self.worker.is_some() && self.snapshot().pending == 0 {
            self.join();
            true
        } else {
            false
        }
    }

    pub(super) fn join(&mut self) {
        if let Some((tx, handle)) = self.worker.take() {
            drop(tx);
            let _ = handle.join();
        }
    }
}

impl Drop for LazyFree {
    fn drop(&mut self) {
        self.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct HeldDrop(mpsc::SyncSender<thread::ThreadId>, mpsc::Receiver<()>);

    impl Drop for HeldDrop {
        fn drop(&mut self) {
            self.0.send(thread::current().id()).unwrap();
            self.1.recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }

    #[test]
    fn pending_lasts_through_destruction_and_saturation_falls_back_inline() {
        let mut queue = LazyFree::default();
        let (entered, observed) = mpsc::sync_channel(1);
        let (resume, wait) = mpsc::channel();
        queue.defer(HeldDrop(entered, wait), 1, 200);
        let worker = observed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(worker, thread::current().id());
        queue.retire_if_idle();
        assert!(queue.worker.is_some());
        for _ in 0..QUEUE_LIMIT {
            queue.defer(vec![0_u8; 10], 2, 10);
        }
        let overflow = Arc::new(());
        queue.defer(Arc::clone(&overflow), 1, 300);
        assert_eq!(Arc::strong_count(&overflow), 1);
        queue.reset_completed();
        let in_flight = queue.snapshot();
        assert_eq!(in_flight.pending, 1 + 2 * QUEUE_LIMIT);
        assert_eq!(in_flight.bytes, 200 + 10 * QUEUE_LIMIT);
        assert_eq!(in_flight.completed, 0);
        resume.send(()).unwrap();
        queue.join();
        assert_eq!(queue.snapshot().completed, in_flight.pending);
        assert_eq!(queue.snapshot().pending, 0);
        assert_eq!(queue.snapshot().bytes, 0);
        queue.reset_completed();
        assert_eq!(queue.snapshot().completed, 0);
    }

    #[test]
    fn shutdown_drains_detached_values() {
        let value = Arc::new(vec![1_u8; 1024]);
        let mut queue = LazyFree::default();
        queue.defer(Arc::clone(&value), 1, 1024);
        drop(queue);
        assert_eq!(Arc::strong_count(&value), 1);
    }
}
