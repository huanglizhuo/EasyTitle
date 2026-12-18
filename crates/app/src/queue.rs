//! Concurrent job queue for GPUI app background work.
//!
//! Pure std: no GPUI dependency, callers drive progress via
//! [`Queue::start_next`] / [`Queue::finish`].

use std::path::{Path, PathBuf};

/// Lifecycle state of a queued item.
#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Running,
    Done(PathBuf),
    Failed(String),
    Cancelled,
}

/// A single job in the queue.
#[derive(Debug, PartialEq)]
pub struct Item {
    pub id: usize,
    pub input: PathBuf,
    pub status: Status,
    pub stage: String,
    pub progress: f32,
}

#[derive(Default)]
pub struct Queue {
    pub items: Vec<Item>,
    next_id: usize,
}

impl Queue {
    /// Enqueue `path` if no pending/running item already uses it.
    /// Returns false on duplicate or empty path. No filesystem checks.
    pub fn push(&mut self, path: PathBuf) -> bool {
        if path.as_os_str().is_empty() {
            return false;
        }
        if is_active(&self.items, &path) {
            return false;
        }
        let item = Item {
            id: self.next_id,
            input: path,
            status: Status::Pending,
            stage: String::new(),
            progress: 0.0,
        };
        self.next_id += 1;
        self.items.push(item);
        true
    }

    /// Number of items still waiting to run.
    pub fn pending(&self) -> usize {
        self.items
            .iter()
            .filter(|it| it.status == Status::Pending)
            .count()
    }

    pub fn running_count(&self) -> usize {
        self.running_items().count()
    }

    pub fn is_running(&self) -> bool {
        self.running_count() > 0
    }

    pub fn running_items(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|it| it.status == Status::Running)
    }

    /// The first running item, retained for callers that only need one row.
    pub fn running(&self) -> Option<&Item> {
        self.running_items().next()
    }

    /// Start the first pending item when the concurrency budget has room.
    pub fn start_next(&mut self, max_concurrent: usize) -> Option<(usize, PathBuf)> {
        if self.running_count() >= max_concurrent {
            return None;
        }
        let item = self
            .items
            .iter_mut()
            .find(|it| it.status == Status::Pending)?;
        item.status = Status::Running;
        item.stage = "正在准备…".into();
        item.progress = 0.0;
        Some((item.id, item.input.clone()))
    }

    pub fn update_progress(&mut self, id: usize, stage: String, progress: f32) {
        if let Some(item) = self
            .items
            .iter_mut()
            .find(|item| item.id == id && item.status == Status::Running)
        {
            item.stage = stage;
            item.progress = progress.clamp(0.0, 1.0);
        }
    }

    /// Finish the item with `id`: `Ok` -> `Done` (even if `cancelled`),
    /// `Err` -> `Cancelled` if `cancelled` else `Failed`. Never auto-starts.
    pub fn finish(&mut self, id: usize, result: Result<PathBuf, String>, cancelled: bool) {
        let Some(item) = self
            .items
            .iter_mut()
            .find(|item| item.id == id && item.status == Status::Running)
        else {
            return;
        };
        item.status = match result {
            Ok(out) => Status::Done(out),
            Err(_) if cancelled => Status::Cancelled,
            Err(e) => Status::Failed(e),
        };
        item.progress = if matches!(item.status, Status::Done(_)) {
            1.0
        } else {
            0.0
        };
    }

    pub fn batch_progress(&self) -> f32 {
        if self.items.is_empty() {
            return 0.0;
        }
        let completed = self
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item.status,
                    Status::Done(_) | Status::Failed(_) | Status::Cancelled
                )
            })
            .count() as f32;
        let running: f32 = self.running_items().map(|item| item.progress).sum();
        ((completed + running) / self.items.len() as f32).clamp(0.0, 1.0)
    }

    /// Re-queue a `Failed` or `Cancelled` item, moving it to the end.
    /// No-op for other states or unknown ids.
    pub fn retry(&mut self, id: usize) -> bool {
        let Some(pos) = self.items.iter().position(|it| it.id == id) else {
            return false;
        };
        let item = &self.items[pos];
        if !matches!(item.status, Status::Failed(_) | Status::Cancelled)
            || is_active(&self.items, &item.input)
        {
            return false;
        }
        let mut item = self.items.remove(pos);
        item.status = Status::Pending;
        item.stage.clear();
        item.progress = 0.0;
        self.items.push(item);
        true
    }

    /// Remove an item unless it is currently running.
    pub fn remove(&mut self, id: usize) {
        self.items
            .retain(|it| it.id != id || it.status == Status::Running);
    }

    /// Drop all `Done` items, keeping everything else in order.
    pub fn clear_finished(&mut self) {
        self.items
            .retain(|it| !matches!(it.status, Status::Done(_)));
    }

    /// Clear everything, but only when idle (nothing running).
    pub fn clear(&mut self) {
        if !self.is_running() {
            self.items.clear();
        }
    }
}

/// True if `path` is pending or running (helper for tests and callers).
fn is_active(items: &[Item], path: &Path) -> bool {
    items
        .iter()
        .any(|it| it.input == path && matches!(it.status, Status::Pending | Status::Running))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn order_and_monotonic_ids() {
        let mut q = Queue::default();
        assert!(q.push(p("a")));
        assert!(q.push(p("b")));
        assert_eq!(q.items.iter().map(|i| i.id).collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(q.start_next(1), Some((0, p("a"))));
        q.finish(0, Ok(p("a.out")), false);
        assert_eq!(q.start_next(1), Some((1, p("b"))));
        q.finish(1, Ok(p("b.out")), false);
        assert_eq!(q.pending(), 0);
    }

    #[test]
    fn rejects_active_duplicates_allows_finished() {
        let mut q = Queue::default();
        assert!(q.push(p("a")));
        assert!(!q.push(p("a")));
        assert_eq!(q.pending(), 1);
        assert_eq!(q.start_next(1), Some((0, p("a"))));
        assert!(!q.push(p("a")));
        q.finish(0, Ok(p("a.out")), false);
        assert!(q.push(p("a")));
        assert_eq!(q.items.iter().filter(|i| i.input == p("a")).count(), 2);
        assert!(is_active(&q.items, Path::new("a")));
    }

    #[test]
    fn no_double_start_at_limit_one() {
        let mut q = Queue::default();
        q.push(p("a"));
        q.push(p("b"));
        assert_eq!(q.start_next(1), Some((0, p("a"))));
        assert_eq!(q.start_next(1), None);
        assert_eq!(q.running().map(|i| i.id), Some(0));
        assert_eq!(q.pending(), 1);
    }

    #[test]
    fn multiple_running_finish_by_exact_id() {
        let mut q = Queue::default();
        for name in ["a", "b", "c"] {
            q.push(p(name));
        }
        assert_eq!(q.start_next(2), Some((0, p("a"))));
        assert_eq!(q.start_next(2), Some((1, p("b"))));
        assert_eq!(q.start_next(2), None);
        q.update_progress(1, "语音识别中".into(), 0.4);
        q.finish(0, Ok(p("a.out")), false);
        assert_eq!(q.running_count(), 1);
        assert_eq!(q.start_next(2), Some((2, p("c"))));
        q.finish(1, Err("boom".into()), false);
        assert_eq!(q.items[1].status, Status::Failed("boom".into()));
        assert_eq!(q.items[2].status, Status::Running);
        assert_eq!(q.items[2].stage, "正在准备…");
        assert!(q.is_running());
        assert_eq!(
            q.running_items().map(|item| item.id).collect::<Vec<_>>(),
            vec![2]
        );
    }

    #[test]
    fn mid_run_additions_use_available_slots() {
        let mut q = Queue::default();
        q.push(p("a"));
        assert_eq!(q.start_next(2), Some((0, p("a"))));
        q.push(p("b"));
        assert_eq!(q.start_next(2), Some((1, p("b"))));
        assert_eq!(q.start_next(2), None);
        q.finish(0, Ok(p("a.out")), false);
        assert_eq!(q.start_next(1), None);
    }

    #[test]
    fn failure_retry_moves_to_end() {
        let mut q = Queue::default();
        q.push(p("a"));
        q.push(p("b"));
        q.start_next(1);
        q.finish(0, Err("boom".into()), false);
        assert_eq!(q.items[0].status, Status::Failed("boom".into()));
        q.retry(0);
        assert_eq!(q.items.len(), 2);
        assert_eq!(q.items[1].input, p("a"));
        assert_eq!(q.items[1].status, Status::Pending);
        assert_eq!(q.start_next(1), Some((1, p("b"))));
        q.retry(0);
        assert_eq!(q.items.iter().filter(|i| i.id == 0).count(), 1);
    }

    #[test]
    fn retry_cannot_duplicate_a_readded_path() {
        let mut q = Queue::default();
        q.push(p("a"));
        q.start_next(1);
        q.finish(0, Err("bad input".into()), false);
        assert!(q.push(p("a")));
        assert!(!q.retry(0));
        assert_eq!(q.pending(), 1);
        assert!(!q.retry(91));
    }

    #[test]
    fn cancellation_resume() {
        let mut q = Queue::default();
        q.push(p("a"));
        q.start_next(1);
        q.finish(0, Err("interrupted".into()), true);
        assert_eq!(q.items[0].status, Status::Cancelled);
        q.retry(0);
        assert_eq!(q.items[0].status, Status::Pending);
        assert_eq!(q.start_next(1), Some((0, p("a"))));
        q.finish(0, Ok(p("a.out")), true);
        assert_eq!(q.items[0].status, Status::Done(p("a.out")));
    }

    #[test]
    fn removal_rules() {
        let mut q = Queue::default();
        q.push(p("a"));
        q.push(p("b"));
        q.start_next(2);
        q.start_next(2);
        q.remove(0);
        q.remove(1);
        assert_eq!(q.items.len(), 2);
        q.finish(0, Ok(p("a.out")), false);
        q.remove(0);
        assert_eq!(q.items.len(), 1);
        q.remove(42);
        q.finish(1, Ok(p("b.out")), false);
        q.remove(1);
        assert!(q.items.is_empty());
    }

    #[test]
    fn clear_semantics() {
        let mut q = Queue::default();
        q.push(p("a"));
        q.push(p("b"));
        q.start_next(1);
        q.finish(0, Ok(p("a.out")), false);
        q.clear_finished();
        assert_eq!(q.items.len(), 1);
        q.clear();
        assert!(q.items.is_empty());

        q.push(p("c"));
        q.start_next(1);
        q.clear();
        assert_eq!(q.items.len(), 1);
    }

    #[test]
    fn progress_is_per_item_and_batch_weighted() {
        let mut q = Queue::default();
        q.push(p("a"));
        q.push(p("b"));
        q.start_next(2);
        q.start_next(2);
        q.update_progress(0, "识别".into(), 0.25);
        q.update_progress(1, "识别".into(), 0.75);
        assert_eq!(q.batch_progress(), 0.5);
        q.update_progress(99, "无效".into(), 1.0);
        q.finish(0, Ok(p("a.out")), false);
        assert_eq!(q.items[0].stage, "识别");
        assert_eq!(q.batch_progress(), 0.875);
        q.finish(1, Err("bad".into()), false);
        assert_eq!(q.batch_progress(), 1.0);
    }
}
