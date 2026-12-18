//! Background worker pool finishing `metal2vulkan-runtime` `VkPipeline` compilation off the RPC path.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use metal2vulkan_runtime::ComputePipelineState;

use super::state::AsyncRenderPipeline;
use super::{PreparedRenderPipeline, VulkanHost};

/// At most this many compiled states or render descriptors wait behind workers.
const MAX_FINISH_JOBS: usize = 64;

enum FinishJob {
    #[cfg(test)]
    Probe(Box<dyn FnOnce() + Send>),
    Compute(ComputePipelineState),
    CompileAndFinishRender {
        prep: Box<PreparedRenderPipeline>,
        slot: Arc<AsyncRenderPipeline>,
        process_ref: u64,
        ref_id: u32,
    },
}

struct FinisherQueue {
    jobs: VecDeque<FinishJob>,
    shutdown: bool,
}

/// Thread pool invoking `finish_pipeline()` asynchronously after pipeline creation replies.
pub(crate) struct PipelineFinisher {
    queue: Arc<(Mutex<FinisherQueue>, Condvar)>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    trace_enabled: bool,
}

impl fmt::Debug for PipelineFinisher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipelineFinisher").finish_non_exhaustive()
    }
}

impl PipelineFinisher {
    /// Spawn `4..=12` worker threads draining queued pipeline compile and finish jobs.
    pub(crate) fn new(trace_enabled: bool) -> Result<Self, String> {
        let count = thread::available_parallelism()
            .map_or(4, usize::from)
            .clamp(4, 12);
        Self::spawn_workers(trace_enabled, count, thread::Builder::spawn)
    }

    fn spawn_workers(
        trace_enabled: bool,
        count: usize,
        mut spawn: impl FnMut(thread::Builder, Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>>,
    ) -> Result<Self, String> {
        let queue = Arc::new((
            Mutex::new(FinisherQueue {
                jobs: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let mut workers = Vec::with_capacity(count);
        let mut last_error = None;
        for idx in 0..count {
            let worker_queue = Arc::clone(&queue);
            let builder = thread::Builder::new().name(format!("xsim-gpud-pipe-{idx}"));
            let work = Box::new(move || worker_loop(&worker_queue, trace_enabled));
            match spawn(builder, work) {
                Ok(handle) => workers.push(handle),
                Err(err) => last_error = Some(err),
            }
        }
        if workers.is_empty() {
            return Err(format!(
                "no pipeline finisher workers started: {last_error:?}"
            ));
        }
        Ok(Self {
            queue,
            workers: Mutex::new(workers),
            trace_enabled,
        })
    }

    pub(crate) fn enqueue_compute(&self, state: ComputePipelineState) {
        self.enqueue(FinishJob::Compute(state));
    }

    pub(crate) fn enqueue_compile_render(
        &self,
        prep: PreparedRenderPipeline,
        slot: Arc<AsyncRenderPipeline>,
        process_ref: u64,
        ref_id: u32,
    ) {
        self.enqueue(FinishJob::CompileAndFinishRender {
            prep: Box::new(prep),
            slot,
            process_ref,
            ref_id,
        });
    }

    /// Called after releasing the host mutex. Saturation puts backpressure
    /// on the requesting thread without blocking the other RPC clients.
    fn enqueue(&self, job: FinishJob) {
        let (lock, cvar) = &*self.queue;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if state.shutdown {
            drop(state);
            if let FinishJob::CompileAndFinishRender { slot, .. } = job {
                slot.resolve(Err("pipeline finisher shutting down".to_owned()));
            }
        } else if state.jobs.len() >= MAX_FINISH_JOBS {
            drop(state);
            run_finish_job(job, self.trace_enabled);
        } else {
            state.jobs.push_back(job);
            cvar.notify_one();
        }
    }

    /// Signal workers to drain all queued jobs and join them before device teardown.
    pub(crate) fn drain_and_join(&self) {
        let (lock, cvar) = &*self.queue;
        {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            state.shutdown = true;
            cvar.notify_all();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            if handle.join().is_err() {
                write_log_line(true, "xsim-gpud pipeline finisher worker panicked");
            }
        }
    }
}

impl Drop for PipelineFinisher {
    fn drop(&mut self) {
        self.drain_and_join();
    }
}

fn worker_loop(queue: &Arc<(Mutex<FinisherQueue>, Condvar)>, trace_enabled: bool) {
    loop {
        let job = {
            let (lock, cvar) = &**queue;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while state.jobs.is_empty() && !state.shutdown {
                state = cvar.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            if state.jobs.is_empty() && state.shutdown {
                return;
            }
            state.jobs.pop_front()
        };
        if let Some(job) = job {
            run_finish_job(job, trace_enabled);
        }
    }
}

fn run_finish_job(job: FinishJob, trace_enabled: bool) {
    match job {
        #[cfg(test)]
        FinishJob::Probe(run) => run(),
        FinishJob::Compute(state) => {
            finish_precompiled("compute", || state.finish_pipeline(), trace_enabled);
        }
        FinishJob::CompileAndFinishRender {
            prep,
            slot,
            process_ref,
            ref_id,
        } => run_compile_render_job(&prep, &slot, process_ref, ref_id, trace_enabled),
    }
}

fn finish_precompiled<E: fmt::Display>(
    kind: &str,
    run: impl FnOnce() -> Result<(), E>,
    trace_enabled: bool,
) {
    let t0 = Instant::now();
    let ok = match run() {
        Ok(()) => 1u8,
        Err(err) => {
            write_log_line(
                true,
                &format!("xsim-gpud background {kind} finish_pipeline failed: {err}"),
            );
            0u8
        }
    };
    let finish_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
    if trace_trace(trace_enabled) {
        let wall_us = now_wall_us();
        write_log_line(
            false,
            &format!(
                "FRAME_TRACE gpud_pipeline_finish ts_wall_us={wall_us} kind={kind} finish_us={finish_us} ok={ok}"
            ),
        );
    }
}

fn run_compile_render_job(
    prep: &PreparedRenderPipeline,
    slot: &AsyncRenderPipeline,
    process_ref: u64,
    ref_id: u32,
    trace_enabled: bool,
) {
    let t_compile = Instant::now();
    match VulkanHost::compile_render_pipeline(prep) {
        Ok(compiled) => {
            let compile_us = u64::try_from(t_compile.elapsed().as_micros()).unwrap_or(u64::MAX);
            let t_finish = Instant::now();
            let ok = match compiled.state.finish_pipeline() {
                Ok(()) => 1u8,
                Err(err) => {
                    write_log_line(
                        true,
                        &format!(
                            "xsim-gpud background render finish_pipeline failed process_ref={process_ref} ref={ref_id}: {err}"
                        ),
                    );
                    0u8
                }
            };
            let finish_us = u64::try_from(t_finish.elapsed().as_micros()).unwrap_or(u64::MAX);
            slot.resolve(Ok((compiled.state, compiled.allocated)));
            if trace_trace(trace_enabled) {
                let wall_us = now_wall_us();
                write_log_line(
                    false,
                    &format!(
                        "FRAME_TRACE gpud_pipeline_finish ts_wall_us={wall_us} kind=render_async process_ref={process_ref} ref={ref_id} compile_us={compile_us} finish_us={finish_us} ok={ok}"
                    ),
                );
            }
        }
        Err(err) => {
            write_log_line(
                true,
                &format!(
                    "xsim-gpud background render compile failed process_ref={process_ref} ref={ref_id}: {err}"
                ),
            );
            slot.resolve(Err(err));
        }
    }
}

fn now_wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

const fn trace_trace(enabled: bool) -> bool {
    enabled
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort pipeline finisher log/trace output"
)]
fn write_log_line(is_stderr: bool, msg: &str) {
    if is_stderr {
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "{msg}");
        let _ = err.flush();
    } else {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{msg}");
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_executes_immediately_with_queue_unlocked() {
        let finisher =
            PipelineFinisher::spawn_workers(false, 1, |builder, _| builder.spawn(|| {})).unwrap();
        for _ in 0..MAX_FINISH_JOBS {
            finisher.enqueue(FinishJob::Probe(Box::new(|| {})));
        }
        let queue = Arc::clone(&finisher.queue);
        let (send, recv) = std::sync::mpsc::channel();
        finisher.enqueue(FinishJob::Probe(Box::new(move || {
            let guard = queue.0.try_lock().unwrap();
            assert_eq!(guard.jobs.len(), MAX_FINISH_JOBS);
            send.send(thread::current().id()).unwrap();
        })));
        assert_eq!(recv.try_recv().unwrap(), thread::current().id());
    }

    #[test]
    fn all_failed_spawns_reject_initialization() {
        let result = PipelineFinisher::spawn_workers(false, 4, |_, _| {
            Err(io::Error::other("injected spawn failure"))
        });
        assert!(result.unwrap_err().contains("injected spawn failure"));
    }
}
