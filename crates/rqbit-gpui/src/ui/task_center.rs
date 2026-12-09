//! Client-side action queue for the GPUI client.
//!
//! Bulk actions and adds are enqueued here and run one at a time, so the rest
//! of the window stays responsive. The Task Center shows progress and lets the
//! user reorder, pause or stop queued work; finished tasks and server-side
//! background events stay in a rolling log.

use crate::api::EventRecord;
use crate::time::Instant;

use super::{TorrentAction, add_panel::QueuedAdd, list_state::FixAction};

pub const HISTORY_LIMIT: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskStatus {
    Queued,
    Running,
    Paused,
    Done,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn label(self) -> &'static str {
        match self {
            TaskStatus::Queued => "queued",
            TaskStatus::Running => "running",
            TaskStatus::Paused => "paused",
            TaskStatus::Done => "done",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
        }
    }
}

pub(crate) struct ActionJob {
    pub id: usize,
    pub action: TorrentAction,
    pub fix: FixAction,
}

pub(crate) enum Job {
    Actions(Vec<ActionJob>),
    Add(Box<QueuedAdd>),
}

pub struct Task {
    pub id: u64,
    pub title: String,
    pub detail: Option<String>,
    pub status: TaskStatus,
    pub done: usize,
    pub total: usize,
    pub message: Option<String>,
    pub error: Option<String>,
    pub background: bool,
    /// "info" | "warning" | "error" for background entries.
    pub severity: String,
    pub created: Instant,
    pub finished: Option<Instant>,
    pub(crate) cancelled: bool,
    pub(crate) job: Option<Job>,
}

impl Task {
    fn new(id: u64, title: String, detail: Option<String>, total: usize) -> Self {
        Self {
            id,
            title,
            detail,
            status: TaskStatus::Queued,
            done: 0,
            total,
            message: None,
            error: None,
            background: false,
            severity: "info".into(),
            created: Instant::now(),
            finished: None,
            cancelled: false,
            job: None,
        }
    }
}

pub struct Tasks {
    pub active: Vec<Task>,
    pub history: Vec<Task>,
    pub paused: bool,
    pub running: bool,
    pub unseen_failures: bool,
    /// Highest server event seq already in the log (0 = nothing yet).
    pub last_event_seq: Option<u64>,
    next_id: u64,
}

impl Default for Tasks {
    fn default() -> Self {
        Self::new()
    }
}

impl Tasks {
    pub fn new() -> Self {
        Self {
            active: Vec::new(),
            history: Vec::new(),
            paused: false,
            running: false,
            unseen_failures: false,
            last_event_seq: None,
            next_id: 1,
        }
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn enqueue_actions(&mut self, verb: &str, jobs: Vec<ActionJob>) -> Option<u64> {
        if jobs.is_empty() {
            return None;
        }
        let total = jobs.len();
        let title = format!(
            "{verb} {total} torrent{}",
            if total == 1 { "" } else { "s" }
        );
        let id = self.id();
        let mut task = Task::new(id, title, None, total);
        task.job = Some(Job::Actions(jobs));
        self.active.push(task);
        Some(id)
    }

    pub fn enqueue_add(&mut self, spec: QueuedAdd) -> u64 {
        let id = self.id();
        let detail = spec.detail.clone();
        let mut task = Task::new(id, spec.title.clone(), detail, 0);
        if let Some(paused) = spec.opts.paused {
            if paused {
                task.detail = Some("Added paused".into());
            }
        }
        task.job = Some(Job::Add(Box::new(spec)));
        self.active.push(task);
        id
    }

    pub fn push_event(&mut self, ev: &EventRecord) {
        let id = self.id();
        let mut task = Task::new(
            id,
            event_title(&ev.kind).to_owned(),
            ev.torrent_name.clone(),
            1,
        );
        task.background = true;
        task.severity = ev.severity.clone();
        task.status = if ev.severity == "error" {
            TaskStatus::Failed
        } else {
            TaskStatus::Done
        };
        task.done = 1;
        task.message = Some(ev.message.clone());
        task.finished = Some(Instant::now());
        if task.status == TaskStatus::Failed {
            self.unseen_failures = true;
        }
        self.history.insert(0, task);
        self.history.truncate(HISTORY_LIMIT);
    }

    pub(crate) fn take_next(&mut self) -> Option<(u64, Job)> {
        if self.running || self.paused {
            return None;
        }
        let task = self
            .active
            .iter_mut()
            .find(|t| t.status == TaskStatus::Queued)?;
        let job = task.job.take()?;
        task.status = TaskStatus::Running;
        let id = task.id;
        self.running = true;
        Some((id, job))
    }

    pub fn progress(&mut self, id: u64, done: usize) {
        if let Some(t) = self.active.iter_mut().find(|t| t.id == id) {
            t.done = if t.total > 0 { done.min(t.total) } else { done };
        }
    }

    pub fn set_message(&mut self, id: u64, message: impl Into<String>) {
        if let Some(t) = self.active.iter_mut().find(|t| t.id == id) {
            t.message = Some(message.into());
        }
    }

    pub fn finish(&mut self, id: u64, error: Option<String>) {
        self.running = false;
        let Some(pos) = self.active.iter().position(|t| t.id == id) else {
            return;
        };
        let mut task = self.active.remove(pos);
        task.finished = Some(Instant::now());
        task.status = if task.cancelled {
            TaskStatus::Cancelled
        } else if error.is_some() {
            TaskStatus::Failed
        } else {
            TaskStatus::Done
        };
        task.error = error;
        if task.status == TaskStatus::Failed {
            self.unseen_failures = true;
        }
        self.history.insert(0, task);
        self.history.truncate(HISTORY_LIMIT);
    }

    pub fn is_cancelled(&self, id: u64) -> bool {
        self.active
            .iter()
            .find(|t| t.id == id)
            .is_none_or(|t| t.cancelled)
    }

    pub fn stop(&mut self, id: u64) {
        let Some(pos) = self.active.iter().position(|t| t.id == id) else {
            return;
        };
        if self.active[pos].status == TaskStatus::Running {
            self.active[pos].cancelled = true;
            return;
        }
        let mut task = self.active.remove(pos);
        task.cancelled = true;
        task.status = TaskStatus::Cancelled;
        task.finished = Some(Instant::now());
        self.history.insert(0, task);
        self.history.truncate(HISTORY_LIMIT);
    }

    pub fn pause_task(&mut self, id: u64) {
        if let Some(t) = self
            .active
            .iter_mut()
            .find(|t| t.id == id && t.status == TaskStatus::Queued)
        {
            t.status = TaskStatus::Paused;
        }
    }

    pub fn resume_task(&mut self, id: u64) {
        if let Some(t) = self
            .active
            .iter_mut()
            .find(|t| t.id == id && t.status == TaskStatus::Paused)
        {
            t.status = TaskStatus::Queued;
        }
    }

    pub fn move_task(&mut self, id: u64, delta: isize) {
        let Some(from) = self.active.iter().position(|t| t.id == id) else {
            return;
        };
        let Some(to) = from.checked_add_signed(delta) else {
            return;
        };
        if to >= self.active.len() || self.active[to].status == TaskStatus::Running {
            return;
        }
        self.active.swap(from, to);
    }

    pub fn clear_finished(&mut self) {
        self.history.clear();
    }

    pub fn active_count(&self) -> usize {
        self.active
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TaskStatus::Running | TaskStatus::Queued | TaskStatus::Paused
                )
            })
            .count()
    }

    pub fn mark_seen(&mut self) {
        self.unseen_failures = false;
    }
}

pub fn event_title(kind: &str) -> &'static str {
    match kind {
        "repair_run" => "Repaired files",
        "repair_file" => "Repaired a file",
        "piece_retry_scheduled" => "Retrying a piece",
        "needs_attention" => "Needs attention",
        "io_error" => "Disk I/O error",
        "disk_full" => "Disk full",
        "disk_space_available" => "Disk space available",
        "damage_detected" => "Damage detected",
        "adoption" => "Adopted files",
        "torrent_error" => "Torrent error",
        "recheck" => "Rechecked a torrent",
        "metadata_resolved" => "Metadata resolved",
        "metadata_failed" => "Metadata failed",
        "torrent_removed" => "Torrent removed",
        "remove_failed" => "Remove failed",
        "rule_fired" => "Rule fired",
        "queue_rotation" => "Seed slot rotation",
        "torrent_moved" => "Torrent moved",
        "move_failed" => "Move failed",
        "category_changed" => "Category changed",
        "cleanup_scan" => "Cleanup scan",
        "cleanup_deleted" => "Cleanup: deleted",
        "cleanup_quarantined" => "Cleanup: quarantined",
        "cleanup_restored" => "Cleanup: restored",
        "cleanup_purged" => "Cleanup: purged",
        _ => "Background action",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: usize) -> ActionJob {
        ActionJob {
            id,
            action: TorrentAction::Start,
            fix: FixAction::Skip,
        }
    }

    #[test]
    fn tasks_run_in_order_and_leave_the_queue() {
        let mut t = Tasks::new();
        let first = t.enqueue_actions("Start", vec![job(1)]).unwrap();
        let second = t.enqueue_actions("Start", vec![job(2)]).unwrap();

        let (id, _) = t.take_next().unwrap();
        assert_eq!(id, first);
        assert!(t.running);
        assert!(t.take_next().is_none(), "one task at a time");

        t.finish(first, None);
        assert!(!t.running);
        assert_eq!(t.history[0].status, TaskStatus::Done);
        assert_eq!(t.history[0].id, first);

        let (id, _) = t.take_next().unwrap();
        assert_eq!(id, second);
        t.finish(second, Some("boom".into()));
        assert_eq!(t.history[0].status, TaskStatus::Failed);
        assert!(t.unseen_failures);
    }

    #[test]
    fn pause_resume_and_stop() {
        let mut t = Tasks::new();
        let id = t.enqueue_actions("Pause", vec![job(1), job(2)]).unwrap();
        t.paused = true;
        assert!(t.take_next().is_none(), "global pause holds the queue");
        t.paused = false;
        t.pause_task(id);
        assert!(t.take_next().is_none(), "a paused task is skipped");
        t.resume_task(id);
        assert!(t.take_next().is_some());

        let mut t = Tasks::new();
        let id = t.enqueue_actions("Start", vec![job(1)]).unwrap();
        t.stop(id);
        assert!(t.active.is_empty());
        assert_eq!(t.history[0].status, TaskStatus::Cancelled);

        let mut t = Tasks::new();
        let id = t.enqueue_actions("Start", vec![job(1)]).unwrap();
        let (taken, _) = t.take_next().unwrap();
        assert_eq!(taken, id);
        t.stop(id);
        assert!(
            t.is_cancelled(id),
            "a running task is flagged for the runner"
        );
    }

    #[test]
    fn reorder_and_active_count() {
        let mut t = Tasks::new();
        let a = t.enqueue_actions("Start", vec![job(1)]).unwrap();
        let b = t.enqueue_actions("Start", vec![job(2)]).unwrap();
        assert_eq!(t.active_count(), 2);
        t.move_task(b, -1);
        assert_eq!(t.active[0].id, b);
        assert_eq!(t.active[1].id, a);
        t.move_task(b, 1);
        assert_eq!(t.active[0].id, a);
    }

    #[test]
    fn background_events_are_capped() {
        let mut t = Tasks::new();
        for seq in 0..(HISTORY_LIMIT as u64 + 10) {
            t.push_event(&EventRecord {
                seq,
                time: String::new(),
                kind: "rule_fired".into(),
                severity: "info".into(),
                torrent_id: None,
                info_hash: None,
                torrent_name: None,
                file_id: None,
                path: None,
                message: format!("event {seq}"),
                count: None,
                details: None,
            });
        }
        assert_eq!(t.history.len(), HISTORY_LIMIT);
        assert!(t.history[0].background);
        t.clear_finished();
        assert!(t.history.is_empty());
    }
}
