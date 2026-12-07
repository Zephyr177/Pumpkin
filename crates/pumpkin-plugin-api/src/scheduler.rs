//! Task scheduling API for plugins.
//!
//! This module provides the ability for plugins to schedule closures to be
//! executed after a delay or repeatedly in the server's main tick loop.
//!
//! # Example
//!
//! ```rust,ignore
//! use pumpkin_plugin_api::scheduler::SchedulerExt;
//!
//! context.schedule_delayed_task(20, |server| {
//!     server.log("One second has passed!");
//! });
//! ```

use crate::wit::pumpkin::plugin::context::Server;
use crate::wit::pumpkin::plugin::scheduler;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// A type alias for a closure that can be scheduled as a task.
///
/// Scheduled callbacks can be re-entered, so mutable captured state must use thread-safe
/// interior mutability.
pub type TaskHandler = Arc<dyn Fn(Server) + Send + Sync>;

struct Task {
    handler: TaskHandler,
    kind: TaskKind,
}

#[derive(Clone, Copy)]
enum TaskKind {
    Delayed,
    Repeating,
}

static TASK_HANDLERS: Mutex<LazyTaskHandlers> = Mutex::new(LazyTaskHandlers::new());

pub(crate) struct LazyTaskHandlers {
    handlers: BTreeMap<u32, Task>,
    next_id: u32,
    by_task: BTreeMap<u32, u32>,
    by_handler: BTreeMap<u32, u32>,
}

impl LazyTaskHandlers {
    const fn new() -> Self {
        Self {
            handlers: BTreeMap::new(),
            next_id: 0,
            by_task: BTreeMap::new(),
            by_handler: BTreeMap::new(),
        }
    }

    fn register(&mut self, handler: TaskHandler, kind: TaskKind) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.handlers.insert(id, Task { handler, kind });
        id
    }

    fn associate_task(&mut self, task_id: u32, handler_id: u32) {
        if self.handlers.contains_key(&handler_id) {
            self.by_task.insert(task_id, handler_id);
            self.by_handler.insert(handler_id, task_id);
        }
    }

    fn dispatch_handler(&mut self, handler_id: u32) -> Option<TaskHandler> {
        let kind = self.handlers.get(&handler_id)?.kind;
        match kind {
            TaskKind::Delayed => {
                self.remove_task_for_handler(handler_id);
                self.handlers.remove(&handler_id).map(|task| task.handler)
            }
            TaskKind::Repeating => self
                .handlers
                .get(&handler_id)
                .map(|task| Arc::clone(&task.handler)),
        }
    }

    fn cancel_task(&mut self, task_id: u32) -> Option<TaskHandler> {
        let handler_id = self.by_task.remove(&task_id)?;
        self.by_handler.remove(&handler_id);
        self.handlers.remove(&handler_id).map(|task| task.handler)
    }

    fn remove_task_for_handler(&mut self, handler_id: u32) {
        if let Some(task_id) = self.by_handler.remove(&handler_id) {
            self.by_task.remove(&task_id);
        }
    }
}

pub(crate) fn dispatch_task(handler_id: u32) -> Option<TaskHandler> {
    TASK_HANDLERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .dispatch_handler(handler_id)
}

/// Extension trait to provide ergonomic task scheduling on `Context` and `Server`.
pub trait SchedulerExt {
    /// Schedules a task to be executed once after the specified number of ticks.
    ///
    /// * `delay_ticks`: Number of game ticks to wait before execution.
    /// * `handler`: Closure to execute.
    ///
    /// Returns a unique task ID.
    fn schedule_delayed_task<F>(&self, delay_ticks: u64, handler: F) -> u32
    where
        F: Fn(Server) + Send + Sync + 'static;

    /// Schedules a task to be executed repeatedly.
    ///
    /// * `delay_ticks`: Number of game ticks to wait before the first execution.
    /// * `period_ticks`: Number of ticks between subsequent executions.
    /// * `handler`: Closure to execute.
    ///
    /// Returns a unique task ID.
    fn schedule_repeating_task<F>(&self, delay_ticks: u64, period_ticks: u64, handler: F) -> u32
    where
        F: Fn(Server) + Send + Sync + 'static;
}

impl SchedulerExt for crate::Context {
    fn schedule_delayed_task<F>(&self, delay_ticks: u64, handler: F) -> u32
    where
        F: Fn(Server) + Send + Sync + 'static,
    {
        schedule_delayed_task(delay_ticks, handler)
    }

    fn schedule_repeating_task<F>(&self, delay_ticks: u64, period_ticks: u64, handler: F) -> u32
    where
        F: Fn(Server) + Send + Sync + 'static,
    {
        schedule_repeating_task(delay_ticks, period_ticks, handler)
    }
}

impl SchedulerExt for crate::Server {
    fn schedule_delayed_task<F>(&self, delay_ticks: u64, handler: F) -> u32
    where
        F: Fn(Self) + Send + Sync + 'static,
    {
        schedule_delayed_task(delay_ticks, handler)
    }

    fn schedule_repeating_task<F>(&self, delay_ticks: u64, period_ticks: u64, handler: F) -> u32
    where
        F: Fn(Self) + Send + Sync + 'static,
    {
        schedule_repeating_task(delay_ticks, period_ticks, handler)
    }
}

/// Lower-level function to schedule a delayed task.
/// Prefer using [`SchedulerExt`] for a more ergonomic API.
pub fn schedule_delayed_task<F>(delay_ticks: u64, handler: F) -> u32
where
    F: Fn(Server) + Send + Sync + 'static,
{
    let handler_id = TASK_HANDLERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(Arc::new(handler), TaskKind::Delayed);
    let task_id = scheduler::schedule_delayed_task(handler_id, delay_ticks);
    TASK_HANDLERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .associate_task(task_id, handler_id);
    task_id
}

/// Lower-level function to schedule a repeating task.
/// Prefer using [`SchedulerExt`] for a more ergonomic API.
pub fn schedule_repeating_task<F>(delay_ticks: u64, period_ticks: u64, handler: F) -> u32
where
    F: Fn(Server) + Send + Sync + 'static,
{
    let handler_id = TASK_HANDLERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(Arc::new(handler), TaskKind::Repeating);
    let task_id = scheduler::schedule_repeating_task(handler_id, delay_ticks, period_ticks);
    TASK_HANDLERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .associate_task(task_id, handler_id);
    task_id
}

/// Cancels a scheduled task.
pub fn cancel_task(task_id: u32) {
    scheduler::cancel_task(task_id);
    let handler = {
        TASK_HANDLERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_task(task_id)
    };
    drop(handler);
}

#[cfg(test)]
mod tests {
    use super::{LazyTaskHandlers, TaskHandler, TaskKind};
    use std::sync::Arc;

    #[test]
    fn completed_and_cancelled_tasks_release_handlers() {
        let mut handlers = LazyTaskHandlers::new();

        let delayed_handler: TaskHandler = Arc::new(|_| {});
        let delayed_weak = Arc::downgrade(&delayed_handler);
        let delayed_handler_id = handlers.register(delayed_handler, TaskKind::Delayed);
        handlers.associate_task(10, delayed_handler_id);
        drop(handlers.dispatch_handler(delayed_handler_id));
        assert!(delayed_weak.upgrade().is_none());

        let repeating_handler: TaskHandler = Arc::new(|_| {});
        let repeating_weak = Arc::downgrade(&repeating_handler);
        let repeating_handler_id = handlers.register(repeating_handler, TaskKind::Repeating);
        handlers.associate_task(11, repeating_handler_id);
        drop(handlers.dispatch_handler(repeating_handler_id));
        assert!(repeating_weak.upgrade().is_some());
        drop(handlers.cancel_task(11));
        assert!(repeating_weak.upgrade().is_none());
    }
}
