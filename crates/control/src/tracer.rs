// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The one OS thread that issues every ptrace request.
//!
//! Linux accepts ptrace requests only from the thread that attached, and a tracee set up
//! with `PTRACE_O_EXITKILL` is killed when that thread exits. Tokio's blocking pool hands
//! jobs to arbitrary threads and retires idle ones after about 10 s, so `DebugSession` work
//! must never run there. This thread lives for the whole process.
//!
//! `InterruptGate` stays outside: `kill(SIGSTOP)` is legal from any thread, so an interrupt
//! still lands while a `continue` occupies this thread.

use anyhow::{anyhow, Result};
use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc;
use std::sync::OnceLock;

type Job = Box<dyn FnOnce() + Send + 'static>;

static TRACER: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
const LEFTOVER_POLL: std::time::Duration = std::time::Duration::from_millis(100);
/// The tracer thread's stack (#741): room for the deepest layout Petard walks.
const TRACER_STACK: usize = 64 << 20;
const TRACER_NAME: &str = "petard-tracer";

fn sender() -> &'static mpsc::Sender<Job> {
    TRACER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name(TRACER_NAME.into())
            // Layouts nest up to `MAX_LAYOUT_NESTING` levels of member walks (#741), a few
            // KiB each in a debug build; only the pages touched are ever committed.
            .stack_size(TRACER_STACK)
            .spawn(move || {
                // Between jobs, detach threads a timed-out `continue` left running.
                loop {
                    match rx.recv_timeout(LEFTOVER_POLL) {
                        Ok(job) => job(),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    crate::debug::detach_stopped_leftovers();
                    // Launched targets let go by `detach` that have exited (#842).
                    crate::debug::reap_detached_children();
                }
            })
            .expect("spawn tracer thread");
        tx
    })
}

/// Spawns the tracer thread now rather than on the first debugger call.
pub fn start() {
    let _ = sender();
}

/// Runs `f` on the tracer thread and waits for its result. A panic in `f` is returned as
/// an error and the thread keeps serving, so live targets survive a bad request.
pub async fn run<R, F>(f: F) -> Result<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let job: Job = Box::new(move || {
        let _ = tx.send(catch_unwind(AssertUnwindSafe(f)));
    });
    sender()
        .send(job)
        .map_err(|_| anyhow!("tracer thread is gone"))?;
    match rx.await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(panic)) => Err(anyhow!("tracer job panicked: {}", panic_text(&panic))),
        Err(_) => Err(anyhow!("tracer thread dropped the job")),
    }
}

/// Runs `f` on the tracer thread from synchronous code (a `Drop`) and waits for it; on
/// the tracer thread itself `f` runs in place. A panic in `f` is caught there as in
/// [`run`]; `None` when `f` panicked or the thread is gone.
pub fn run_blocking<R, F>(f: F) -> Option<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    if std::thread::current().name() == Some(TRACER_NAME) {
        return catch_unwind(AssertUnwindSafe(f)).ok();
    }
    let (tx, rx) = mpsc::channel();
    let job: Job = Box::new(move || {
        let _ = tx.send(catch_unwind(AssertUnwindSafe(f)));
    });
    sender().send(job).ok()?;
    rx.recv().ok()?.ok()
}

/// Tests that park a `continue` on the shared tracer thread take this so another test's
/// job never queues behind a target nobody interrupts yet.
#[cfg(test)]
pub(crate) static TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn panic_text(panic: &Box<dyn Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn every_job_runs_on_the_same_named_thread() {
        let a = run(|| std::thread::current().id()).await.unwrap();
        let b = tokio::spawn(run(|| std::thread::current().id()))
            .await
            .unwrap()
            .unwrap();
        let name = run(|| std::thread::current().name().map(str::to_string))
            .await
            .unwrap();
        assert_eq!(a, b);
        assert_ne!(a, std::thread::current().id());
        assert_eq!(name.as_deref(), Some("petard-tracer"));
    }

    #[tokio::test]
    async fn a_panicking_job_is_an_error_and_the_thread_survives() {
        let before = run(|| std::thread::current().id()).await.unwrap();
        let err = run(|| -> u8 { panic!("boom") }).await.unwrap_err();
        assert!(format!("{err:#}").contains("boom"), "{err:#}");
        assert_eq!(run(|| std::thread::current().id()).await.unwrap(), before);
    }
}
