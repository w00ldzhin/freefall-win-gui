//! Task history (sprint 4): the last N finished tasks, kept locally.
//!
//! Storage: `%APPDATA%\freefall-win-gui\history.json` — a JSON list of
//! [`HistoryEntry`] (task text, mode, target app, time, status, step count).
//! The list is capped ([`HISTORY_LIMIT`], newest first); the user can clear
//! it and replay any entry (the replay rides a normal `input.text.append`
//! with `replay: true` — protocol 3.15: a replay is never remembered).
//!
//! Reference: `app/Sources/FreefallApp/HistoryView.swift` (tasks by day,
//! replay in dry-run). The six clocks (clock.report) are a later refinement;
//! the MVP records the step count only.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The list keeps the newest N entries; older ones are dropped.
pub const HISTORY_LIMIT: usize = 50;

/// One finished (or stopped) task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    /// The task text (title).
    pub text: String,
    /// dry-run | background | drive | guide.
    pub mode: String,
    /// The bound target app (Private mode), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_app: Option<String>,
    /// Unix seconds, UTC.
    pub ts: i64,
    /// running | done | stopped | error.
    pub status: String,
    /// Planned commands (steps) the task ran through.
    pub steps: u32,
}

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The persisted list: newest first, capped at `limit`.
pub struct HistoryStore {
    entries: Vec<HistoryEntry>,
    limit: usize,
}

impl HistoryStore {
    pub fn new(limit: usize) -> Self {
        Self {
            entries: Vec::new(),
            limit,
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Newest first.
    pub fn list(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// Add an entry (newest first) and cap the list at `limit`.
    pub fn add(&mut self, entry: HistoryEntry) {
        self.entries.insert(0, entry);
        self.entries.truncate(self.limit);
    }

    /// Drop everything.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Load the JSON list; a missing file is an empty history.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let entries: Vec<HistoryEntry> = serde_json::from_str(&text)
                    .map_err(|e| format!("parse {}: {e}", path.display()))?;
                Ok(Self {
                    entries,
                    limit: HISTORY_LIMIT,
                })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::new(HISTORY_LIMIT)),
            Err(err) => Err(format!("read {}: {err}", path.display())),
        }
    }

    /// Write the JSON list (a temp file + rename, so a crash mid-write
    /// cannot leave a half history behind).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        let text = serde_json::to_string_pretty(&self.entries).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// The in-flight task the router tracks: begun on `task.updated` (active),
/// stepped by `computer.commands` batches, filed on done/stopped.
struct CurrentTask {
    text: String,
    mode: String,
    target_app: Option<String>,
    started_ts: i64,
    steps: u32,
}

struct TrackerInner {
    store: HistoryStore,
    current: Option<CurrentTask>,
    path: Option<PathBuf>,
}

impl TrackerInner {
    /// File a finished task into the store (newest first).
    fn file(&mut self, task: CurrentTask, status: &str) {
        self.store.add(HistoryEntry {
            text: task.text,
            mode: task.mode,
            target_app: task.target_app,
            ts: task.started_ts,
            status: status.to_string(),
            steps: task.steps,
        });
    }
}

/// The live history: the persisted list plus the task being tracked, shared
/// between the commands (list/clear/replay) and the session router (begin/
/// note/finish). Every filing persists, so a crash loses at most the task
/// in flight.
pub struct HistoryTracker {
    inner: Mutex<TrackerInner>,
}

impl HistoryTracker {
    /// Load the history from `path` (a missing file starts empty).
    pub fn load(path: &Path) -> Self {
        let store = HistoryStore::load(path).unwrap_or_else(|e| {
            log::warn!("history: {e} (starting empty)");
            HistoryStore::new(HISTORY_LIMIT)
        });
        Self {
            inner: Mutex::new(TrackerInner {
                store,
                current: None,
                path: Some(path.to_path_buf()),
            }),
        }
    }

    fn persist(inner: &TrackerInner) {
        if let Some(path) = &inner.path {
            if let Err(e) = inner.store.save(path) {
                log::warn!("history: save {}: {e}", path.display());
            }
        }
    }

    /// The task in flight begins (a fresh `task.updated` with state active).
    /// A previous task that never got finished (the session died) is filed
    /// as stopped first — the history never keeps a phantom "running".
    pub fn begin(&self, text: &str, mode: &str, target_app: Option<&str>) {
        let mut inner = self.inner.lock().expect("history poisoned");
        if let Some(stale) = inner.current.take() {
            inner.file(stale, "stopped");
            Self::persist(&inner);
        }
        inner.current = Some(CurrentTask {
            text: text.to_string(),
            mode: mode.to_string(),
            target_app: target_app.map(str::to_string),
            started_ts: now_ts(),
            steps: 0,
        });
    }

    /// A `computer.commands` batch added `n` planned steps to the task.
    pub fn note_commands(&self, n: u32) {
        let mut inner = self.inner.lock().expect("history poisoned");
        if let Some(current) = &mut inner.current {
            current.steps = current.steps.saturating_add(n);
        }
    }

    /// File the current task under `status` (done | stopped | error) and
    /// persist. A no-op when nothing is in flight.
    pub fn finish(&self, status: &str) {
        let mut inner = self.inner.lock().expect("history poisoned");
        if let Some(task) = inner.current.take() {
            inner.file(task, status);
            Self::persist(&inner);
        }
    }

    /// The history, newest first.
    pub fn list(&self) -> Vec<HistoryEntry> {
        self.inner
            .lock()
            .expect("history poisoned")
            .store
            .list()
            .to_vec()
    }

    /// Drop the whole history and persist the empty list.
    pub fn clear(&self) {
        let mut inner = self.inner.lock().expect("history poisoned");
        inner.current = None;
        inner.store.clear();
        Self::persist(&inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> HistoryEntry {
        HistoryEntry {
            text: text.to_string(),
            mode: "dry-run".to_string(),
            target_app: None,
            ts: 1000,
            status: "done".to_string(),
            steps: 1,
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "freefall-win-gui-history-{name}-{}.json",
            std::process::id()
        ))
    }

    #[test]
    fn newest_entry_goes_to_the_front() {
        let mut store = HistoryStore::new(50);
        store.add(entry("old"));
        store.add(entry("new"));
        let list = store.list();
        assert_eq!(list[0].text, "new");
        assert_eq!(list[1].text, "old");
    }

    #[test]
    fn list_caps_at_the_limit_dropping_the_oldest() {
        let mut store = HistoryStore::new(5);
        for i in 0..8 {
            store.add(entry(&format!("t{i}")));
        }
        let list = store.list();
        assert_eq!(list.len(), 5, "the list stays capped");
        assert_eq!(list[0].text, "t7", "the newest stays");
        assert_eq!(list[4].text, "t3", "the oldest are dropped");
    }

    #[test]
    fn entries_round_trip_through_json() {
        let path = temp_path("roundtrip");
        let _ = std::fs::remove_file(&path);
        let mut store = HistoryStore::new(50);
        store.add(HistoryEntry {
            text: "open notepad".to_string(),
            mode: "background".to_string(),
            target_app: Some("notepad".to_string()),
            ts: 1234,
            status: "done".to_string(),
            steps: 4,
        });
        store.save(&path).unwrap();
        let back = HistoryStore::load(&path).unwrap();
        assert_eq!(back.list(), store.list());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_missing_file_is_empty() {
        let path = temp_path("missing");
        let _ = std::fs::remove_file(&path);
        let store = HistoryStore::load(&path).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn clear_empties_the_store() {
        let mut store = HistoryStore::new(50);
        store.add(entry("a"));
        store.clear();
        assert!(store.is_empty());
    }

    #[test]
    fn tracker_finish_files_the_current_task_with_steps_and_status() {
        let path = temp_path("tracker");
        let _ = std::fs::remove_file(&path);
        let tracker = HistoryTracker::load(&path);
        tracker.begin("open notepad and type hello", "dry-run", None);
        tracker.note_commands(3);
        tracker.finish("done");
        let list = tracker.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].text, "open notepad and type hello");
        assert_eq!(list[0].mode, "dry-run");
        assert_eq!(list[0].steps, 3);
        assert_eq!(list[0].status, "done");
        assert!(list[0].ts > 0);
        // The record survived a reload: it is persisted.
        let reloaded = HistoryTracker::load(&path);
        assert_eq!(reloaded.list().len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tracker_ignores_finish_without_a_current_task() {
        let path = temp_path("nofinish");
        let _ = std::fs::remove_file(&path);
        let tracker = HistoryTracker::load(&path);
        tracker.finish("done");
        assert!(tracker.list().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tracker_clear_empties_history() {
        let path = temp_path("clear");
        let _ = std::fs::remove_file(&path);
        let tracker = HistoryTracker::load(&path);
        tracker.begin("task", "dry-run", None);
        tracker.finish("done");
        assert_eq!(tracker.list().len(), 1);
        tracker.clear();
        assert!(tracker.list().is_empty());
        let _ = std::fs::remove_file(&path);
    }
}