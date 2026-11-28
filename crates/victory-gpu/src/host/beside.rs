//! A kept thread for work the relay does beside a landing
//! (`VICTORY_TEXBACK_WORKER=1`, `crate::cuts`): the texture read-backs of
//! `VICTORY_RELAY_LABELS_FIRST`. Before, each landing with texture read-backs
//! made a thread of its own for them and joined it (360 threads in 20 s in
//! profile run 2; thread start-up and the DLLs' thread attach were a quarter
//! of that thread's time).
//!
//! The same work in the same order: one job at a time, in the order given
//! (one thread, a FIFO), and the relay waits for each job as it joined the
//! thread ([`Landing::wait`]). A job that panics is caught on the kept thread
//! and the panic goes on at the wait, as `JoinHandle::join` gave it back.
//! The job (and what it holds) is dropped on the kept thread before the wait
//! returns, as a joined thread's closure was gone after `join`.
//!
//! Locks: the kept thread takes only what the job takes (for texture
//! read-backs: the title-memory mapping lock, read side, then `texback`'s
//! tickets, as `texback::land` always did). The relay holds none of them
//! when it waits. The queue's lock and a landing's lock are never held while
//! a job runs or while anything else is taken.

use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type Job = Box<dyn FnOnce() + Send>;

/// The end of one job: `None` while it runs, then how it ended.
pub(super) struct Landing {
    ended: Mutex<Option<std::thread::Result<()>>>,
    done: Condvar,
}

impl Landing {
    fn new() -> Arc<Self> {
        Arc::new(Self { ended: Mutex::new(None), done: Condvar::new() })
    }

    fn end(&self, how: std::thread::Result<()>) {
        *self.ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(how);
        self.done.notify_all();
    }

    /// Waits until the job has run; a panic of it goes on here.
    pub(super) fn wait(&self) {
        let mut ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match ended.take() {
                Some(Ok(())) => return,
                Some(Err(panic)) => {
                    drop(ended);
                    std::panic::resume_unwind(panic);
                }
                None => ended = self.done.wait(ended).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }
}

/// Runs `job` on the kept thread `name` (made the first time), and its end
/// is waited for with the [`Landing`]. `None` if there is no such thread:
/// the job comes back, for the caller to run where it did before.
fn run_on(queue: &'static OnceLock<Option<Mutex<Sender<(Job, Arc<Landing>)>>>>, name: &str, job: Job) -> Result<Arc<Landing>, Job> {
    let sender = queue.get_or_init(|| {
        let (send, receive) = channel::<(Job, Arc<Landing>)>();
        let made = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
            for (job, landing) in receive {
                let how = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                // (`job` and its captures were dropped by the call.)
                landing.end(how);
            }
        });
        match made {
            Ok(_) => {
                tracing::info!("{name}: a kept thread for the relay's texture read-backs (VICTORY_TEXBACK_WORKER=1)");
                Some(Mutex::new(send))
            }
            Err(e) => {
                tracing::warn!(error = %e, "{name}: no kept thread, the read-backs land as before");
                None
            }
        }
    });
    let Some(sender) = sender else {
        return Err(job);
    };
    let landing = Landing::new();
    let sent = sender.lock().unwrap_or_else(|e| e.into_inner()).send((job, landing.clone()));
    match sent {
        Ok(()) => Ok(landing),
        // (The thread is gone, which it is not: it catches panics.)
        Err(std::sync::mpsc::SendError((job, _))) => Err(job),
    }
}

/// [`run_on`] the kept `victory-texback` thread.
pub(super) fn texture_backs(job: Job) -> Result<Arc<Landing>, Job> {
    static QUEUE: OnceLock<Option<Mutex<Sender<(Job, Arc<Landing>)>>>> = OnceLock::new();
    run_on(&QUEUE, "victory-texback", job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Jobs run one after the other in the order given, each is waited for,
    /// what a job holds is gone when its wait returns, and a panic goes on
    /// at the wait while the thread keeps running later jobs.
    #[test]
    fn jobs_run_in_order_and_a_panic_goes_on_at_the_wait() {
        static QUEUE: OnceLock<Option<Mutex<Sender<(Job, Arc<Landing>)>>>> = OnceLock::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let held = Arc::new(AtomicUsize::new(0));
        let mut landings = Vec::new();
        for n in 0..8 {
            let (seen, held) = (seen.clone(), held.clone());
            let landing = run_on(&QUEUE, "victory-test-beside", Box::new(move || {
                let _ = &held;
                seen.lock().unwrap().push(n);
            }))
            .ok()
            .expect("a kept thread");
            landings.push(landing);
        }
        for landing in &landings {
            landing.wait();
        }
        assert_eq!(*seen.lock().unwrap(), (0..8).collect::<Vec<_>>());
        // Every job's clone was dropped before its end was told.
        assert_eq!(Arc::strong_count(&held), 1);

        let panicking = run_on(&QUEUE, "victory-test-beside", Box::new(|| panic!("a job that panics"))).ok().unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| panicking.wait()));
        assert!(caught.is_err());
        let after = run_on(&QUEUE, "victory-test-beside", Box::new(|| {})).ok().unwrap();
        after.wait();
    }
}
