//! Background worker pool finishing `metal2vulkan-runtime` `VkPipeline` compilation off the RPC path.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use metal2vulkan_runtime::{ComputePipelineState, RenderPipelineState};

enum FinishJob {
    Render(RenderPipelineState),
    Compute(ComputePipelineState),
}

struct FinisherQueue {
    jobs: VecDeque<FinishJob>,
    shutdown: bool,
}

/// Thread pool invoking `finish_pipeline()` asynchronously after pipeline creation replies.
pub(crate) struct PipelineFinisher {
    queue: Arc<(Mutex<FinisherQueue>, Condvar)>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl fmt::Debug for PipelineFinisher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipelineFinisher").finish_non_exhaustive()
    }
}

impl PipelineFinisher {
    /// Spawn `2..=4` worker threads draining queued pipeline finish jobs.
    pub(crate) fn new(trace_enabled: bool) -> Self {
        let count = thread::available_parallelism()
            .map_or(2, usize::from)
            .clamp(2, 4);
        let queue = Arc::new((
            Mutex::new(FinisherQueue {
                jobs: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let worker_queue = Arc::clone(&queue);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("xsim-gpud-pipe-{idx}"))
                .spawn(move || worker_loop(&worker_queue, trace_enabled))
            {
                workers.push(handle);
            }
        }
        Self {
            queue,
            workers: Mutex::new(workers),
        }
    }

    pub(crate) fn enqueue_render(&self, state: RenderPipelineState) {
        self.enqueue(FinishJob::Render(state));
    }

    pub(crate) fn enqueue_compute(&self, state: ComputePipelineState) {
        self.enqueue(FinishJob::Compute(state));
    }

    fn enqueue(&self, job: FinishJob) {
        let (lock, cvar) = &*self.queue;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.shutdown {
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
    let t0 = Instant::now();
    let (kind, res) = match job {
        FinishJob::Render(state) => ("render", state.finish_pipeline()),
        FinishJob::Compute(state) => ("compute", state.finish_pipeline()),
    };
    let finish_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
    let ok = match res {
        Ok(()) => 1u8,
        Err(err) => {
            write_log_line(
                true,
                &format!("xsim-gpud background {kind} finish_pipeline failed: {err}"),
            );
            0u8
        }
    };
    if trace_trace(trace_enabled) {
        let wall_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
        write_log_line(
            false,
            &format!(
                "FRAME_TRACE gpud_pipeline_finish ts_wall_us={wall_us} kind={kind} finish_us={finish_us} ok={ok}"
            ),
        );
    }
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
