use std::sync::Arc;
use std::pin::Pin;
use std::future::Future;
use crossbeam::queue::SegQueue;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskPriority {
    Low = 0,
    Normal = 1,
    High = 2,
    Critical = 3,
}

pub struct Scheduler {
    io_queue: Arc<SegQueue<Box<dyn FnOnce() + Send + 'static>>>,
    cpu_queue: Arc<SegQueue<Box<dyn FnOnce() + Send + 'static>>>,
    js_queue: Arc<SegQueue<Box<dyn FnOnce() + Send + 'static>>>,
    worker_threads: usize,
}

impl Scheduler {
    pub fn new() -> Result<Self, anyhow::Error> {
        let worker_threads = num_cpus::get().max(2);
        Ok(Self {
            io_queue: Arc::new(SegQueue::new()),
            cpu_queue: Arc::new(SegQueue::new()),
            js_queue: Arc::new(SegQueue::new()),
            worker_threads,
        })
    }

    pub fn spawn_io<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.io_queue.push(Box::new(f));
    }

    pub fn spawn_cpu<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.cpu_queue.push(Box::new(f));
    }

    pub fn spawn_js<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.js_queue.push(Box::new(f));
    }

    pub fn spawn_priority<F>(&self, priority: TaskPriority, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        match priority {
            TaskPriority::Low | TaskPriority::Normal => self.spawn_cpu(f),
            TaskPriority::High => self.spawn_io(f),
            TaskPriority::Critical => self.spawn_js(f),
        }
    }

    pub fn worker_count(&self) -> usize {
        self.worker_threads
    }
}

pub struct JsTask {
    pub priority: TaskPriority,
    pub future: Pin<Box<dyn Future<Output = JsOutcome> + Send>>,
}

pub enum JsOutcome {
    Complete,
    Yielded,
    Error(anyhow::Error),
}

pub struct SchedulerImpl {
    inner: Scheduler,
}

impl SchedulerImpl {
    pub fn new() -> Result<Self, anyhow::Error> {
        Ok(Self {
            inner: Scheduler::new()?,
        })
    }

    pub fn scheduler(&self) -> &Scheduler {
        &self.inner
    }
}

impl Default for SchedulerImpl {
    fn default() -> Self {
        Self::new().unwrap()
    }
}