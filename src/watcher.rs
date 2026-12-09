//! Watches the shared folder and publishes changes as [`Event`]s.
//!
//! `notify` events are only a hint that something changed. One file write
//! can produce many of them, and they differ by OS. So instead of
//! translating them, we wait for things to calm down, rescan the folder,
//! and diff the result against the last scan. That makes the events
//! correct no matter which raw events arrived.
//!
//! When the PC switches to another folder, the watcher moves to it and
//! tells every page to refetch the list.
//!
//! Folders inside the shared folder are watched only while a page has one
//! open ([`Viewers`]), so sharing a whole drive costs nothing extra.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::config::SharedDir;
use crate::events::Event;
use crate::files::{self, FileEntry, Scan};
use crate::sanitize::is_partial;
use crate::server::AppState;

/// Wait this long without new events before rescanning.
const QUIET: Duration = Duration::from_millis(250);
/// But never longer than this after the first event, so a long copy
/// writing continuously can't postpone updates forever.
const MAX_DELAY: Duration = Duration::from_secs(1);
/// While a file is still being copied, check again this often.
const BUSY_RECHECK: Duration = Duration::from_secs(1);
/// A rescan now and then, in case Windows drops notifications on a busy folder.
const SAFETY_RESCAN: Duration = Duration::from_secs(30);
/// Polling interval when the folder can't be watched (some network drives).
const POLL: Duration = Duration::from_secs(2);

type Snapshot = HashMap<String, FileEntry>;

/// Folders open on pages are watched up to this many at once. Past it, a
/// page still works; it just updates when refreshed.
const MAX_OPEN_FOLDERS: usize = 64;

/// Takes the first snapshot and registers the watcher before returning, so
/// anything that changes afterwards is reported. The task stops on shutdown.
pub async fn start(state: AppState) -> JoinHandle<()> {
    let signal = Arc::new(Notify::new());
    let mut folder = state.share.subscribe();
    let dir = folder.borrow_and_update().canonical.clone();
    let watcher = watch_or_poll(&dir, signal.clone());
    let (known, folders) = snapshot(&state).await.unwrap_or_default();
    tokio::spawn(run(state, signal, folder, watcher, known, folders))
}

async fn run(
    state: AppState,
    signal: Arc<Notify>,
    mut folder: watch::Receiver<Arc<SharedDir>>,
    mut watcher: Option<RecommendedWatcher>,
    mut known: Snapshot,
    mut known_folders: Vec<String>,
) {
    let mut shutdown = state.shutdown_signal();
    let mut busy = false;
    loop {
        let idle = if watcher.is_some() {
            SAFETY_RESCAN
        } else {
            POLL
        };
        let wait = if busy { BUSY_RECHECK } else { idle };
        let mut switched = false;
        tokio::select! {
            () = signal.notified() => settle(&signal).await,
            () = tokio::time::sleep(wait) => {}
            changed = folder.changed() => {
                // The sender lives as long as the server state.
                if changed.is_err() {
                    break;
                }
                let dir = folder.borrow_and_update().canonical.clone();
                // Stop watching the old folder before watching the new one.
                drop(watcher.take());
                watcher = watch_or_poll(&dir, signal.clone());
                switched = true;
            }
            _ = shutdown.changed() => break,
        }
        let view = state.share.view();
        let scan = match tokio::task::spawn_blocking(move || files::scan(&view)).await {
            Ok(Ok(scan)) => Some(scan),
            Ok(Err(e)) => {
                tracing::debug!("rescan failed: {e}");
                None
            }
            Err(e) => {
                tracing::debug!("rescan task failed: {e}");
                None
            }
        };
        if switched {
            // A list of removals and additions would replay the whole
            // switch file by file; a refetch is one request.
            (known, known_folders) = scan.map(split).unwrap_or_default();
            let _ = state.events.send(Event::Resync);
            continue;
        }
        let Some(scan) = scan else { continue };
        busy = scan.busy > 0;
        let (now, folders) = split(scan);
        if folders != known_folders {
            // Pages at the top refetch to show the new folder list.
            let _ = state.events.send(Event::FolderChanged {
                path: String::new(),
            });
            known_folders = folders;
        }
        for event in diff(&known, &now) {
            // No receivers just means no page is open.
            let _ = state.events.send(event);
        }
        known = now;
    }
    drop(watcher);
}

fn into_snapshot(files: Vec<FileEntry>) -> Snapshot {
    files.into_iter().map(|f| (f.name.clone(), f)).collect()
}

/// The files, and the names of the folders, in one scan.
fn split(scan: Scan) -> (Snapshot, Vec<String>) {
    let folders = scan.folders.into_iter().map(|f| f.name).collect();
    (into_snapshot(scan.files), folders)
}

async fn snapshot(state: &AppState) -> Option<(Snapshot, Vec<String>)> {
    let view = state.share.view();
    let scan = tokio::task::spawn_blocking(move || files::scan(&view))
        .await
        .ok()?
        .ok()?;
    Some(split(scan))
}

// ---- Folders open on pages ----

/// The folders inside the shared folder that pages have open. Each is
/// watched while at least one page holds a [`Seat`] in it, and its pages
/// get [`Event::FolderChanged`] when what they'd list changes.
#[derive(Clone, Default)]
pub struct Viewers(Arc<Mutex<HashMap<RoomKey, Room>>>);

/// The shared folder and the path from it: the same folder under another
/// shared folder is another room, with another path to report.
type RoomKey = (PathBuf, String);

struct Room {
    seats: usize,
    task: JoinHandle<()>,
}

/// A page's hold on an open folder. Dropping it leaves.
pub struct Seat {
    viewers: Viewers,
    key: RoomKey,
}

impl Viewers {
    /// `dir` is the canonical folder at `rel` inside the shared folder
    /// `root`, as [`files::resolve_dir`] gave it. `None` if too many
    /// folders are open already.
    pub fn join(&self, state: &AppState, root: PathBuf, dir: PathBuf, rel: String) -> Option<Seat> {
        let key = (root, rel);
        let mut rooms = self.lock();
        if let Some(room) = rooms.get_mut(&key) {
            room.seats += 1;
        } else {
            if rooms.len() >= MAX_OPEN_FOLDERS {
                tracing::debug!("not watching another open folder: {} are", rooms.len());
                return None;
            }
            let task = tokio::spawn(watch_open_folder(
                state.clone(),
                key.0.clone(),
                dir,
                key.1.clone(),
            ));
            rooms.insert(key.clone(), Room { seats: 1, task });
        }
        Some(Seat {
            viewers: self.clone(),
            key,
        })
    }

    /// How many folders are being watched for pages.
    pub fn open(&self) -> usize {
        self.lock().len()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<RoomKey, Room>> {
        // A panic elsewhere can't leave the map half-changed.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut rooms = self.viewers.lock();
        if let Some(room) = rooms.get_mut(&self.key) {
            room.seats = room.seats.saturating_sub(1);
            if room.seats == 0
                && let Some(room) = rooms.remove(&self.key)
            {
                room.task.abort();
            }
        }
    }
}

/// What a page shows for a folder; a change means it should refetch.
#[derive(PartialEq, Eq)]
struct Listing {
    files: Vec<FileEntry>,
    folders: Vec<String>,
}

async fn look(state: &AppState, dir: &Path) -> Option<(Listing, bool)> {
    let view = state.share.view();
    let dir = dir.to_path_buf();
    let scan = tokio::task::spawn_blocking(move || files::scan_dir(&view, &dir))
        .await
        .ok()?
        .ok()?;
    let busy = scan.busy > 0;
    let folders = scan.folders.into_iter().map(|f| f.name).collect();
    Some((
        Listing {
            files: scan.files,
            folders,
        },
        busy,
    ))
}

/// Watches one open folder until its last page leaves (the task is
/// aborted), the PC shares another folder, or Beam stops.
async fn watch_open_folder(state: AppState, root: PathBuf, dir: PathBuf, rel: String) {
    let signal = Arc::new(Notify::new());
    // Quietly polls if the folder can't be watched; the top-level watcher
    // already told the person at the PC.
    let watcher = watch(&dir, signal.clone());
    let mut shutdown = state.shutdown_signal();
    let (mut known, mut busy) = match look(&state, &dir).await {
        Some((listing, busy)) => (Some(listing), busy),
        None => (None, false),
    };
    loop {
        let wait = if busy {
            BUSY_RECHECK
        } else if watcher.is_some() {
            SAFETY_RESCAN
        } else {
            POLL
        };
        tokio::select! {
            () = signal.notified() => settle(&signal).await,
            () = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => break,
        }
        // Pages leave folders of the old shared folder by themselves.
        if state.share.dir() != root {
            break;
        }
        let now = look(&state, &dir).await;
        busy = now.as_ref().is_some_and(|(_, busy)| *busy);
        let now = now.map(|(listing, _)| listing);
        if now != known {
            let _ = state
                .events
                .send(Event::FolderChanged { path: rel.clone() });
            known = now;
        }
    }
    drop(watcher);
}

/// Watches `dir`, or says it will poll instead (some network drives).
fn watch_or_poll(dir: &Path, signal: Arc<Notify>) -> Option<RecommendedWatcher> {
    let watcher = watch(dir, signal);
    if watcher.is_none() {
        tracing::warn!(
            "Can't watch the shared folder for changes; checking it every {} seconds instead.",
            POLL.as_secs()
        );
    }
    watcher
}

/// Returns once events stop for [`QUIET`], or [`MAX_DELAY`] after the first.
async fn settle(signal: &Notify) {
    let deadline = tokio::time::Instant::now() + MAX_DELAY;
    while tokio::time::Instant::now() < deadline {
        if tokio::time::timeout(QUIET, signal.notified())
            .await
            .is_err()
        {
            return;
        }
    }
}

fn watch(dir: &Path, signal: Arc<Notify>) -> Option<RecommendedWatcher> {
    let handler = move |res: notify::Result<notify::Event>| match res {
        Ok(event) if is_relevant(&event) => signal.notify_one(),
        Ok(_) => {}
        Err(e) => {
            // An error can mean lost events, so rescan to be safe.
            tracing::debug!("watch error: {e}");
            signal.notify_one();
        }
    };
    let mut watcher = match notify::recommended_watcher(handler) {
        Ok(w) => w,
        Err(e) => {
            tracing::debug!("could not create a watcher: {e}");
            return None;
        }
    };
    if let Err(e) = watcher.watch(dir, RecursiveMode::NonRecursive) {
        tracing::debug!("could not watch {}: {e}", dir.display());
        return None;
    }
    Some(watcher)
}

/// False for events that can't change the listing: activity on upload
/// temp files (which would otherwise rescan on every chunk), and files
/// being opened or read (our own downloads, on Linux).
pub fn is_relevant(event: &notify::Event) -> bool {
    if event.need_rescan() {
        return true;
    }
    if let EventKind::Access(kind) = event.kind
        && kind != AccessKind::Close(AccessMode::Write)
    {
        return false;
    }
    event.paths.is_empty()
        || event.paths.iter().any(|p| {
            p.file_name()
                .is_none_or(|n| !is_partial(&n.to_string_lossy()))
        })
}

/// Events that turn `before` into `after`: removals first, then additions
/// and changes.
pub fn diff(before: &Snapshot, after: &Snapshot) -> Vec<Event> {
    let mut removed: Vec<&String> = before.keys().filter(|k| !after.contains_key(*k)).collect();
    removed.sort();
    let mut added: Vec<&FileEntry> = after
        .values()
        .filter(|f| before.get(&f.name) != Some(*f))
        .collect();
    added.sort_by(|a, b| {
        a.modified
            .cmp(&b.modified)
            .then_with(|| a.name.cmp(&b.name))
    });

    removed
        .into_iter()
        .map(|name| Event::FileRemoved { name: name.clone() })
        .chain(added.into_iter().map(|f| Event::FileAdded {
            name: f.name.clone(),
            size: f.size,
            modified: f.modified,
        }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, ModifyKind};
    use std::path::PathBuf;

    fn entry(name: &str, size: u64, modified: u64) -> FileEntry {
        FileEntry {
            name: name.into(),
            size,
            modified,
        }
    }

    fn snap(entries: &[FileEntry]) -> Snapshot {
        entries
            .iter()
            .map(|f| (f.name.clone(), f.clone()))
            .collect()
    }

    #[test]
    fn diff_reports_adds_removes_and_changes() {
        let before = snap(&[
            entry("keep", 1, 1),
            entry("gone", 1, 1),
            entry("grows", 1, 1),
        ]);
        let after = snap(&[
            entry("keep", 1, 1),
            entry("grows", 9, 2),
            entry("new", 5, 3),
        ]);
        assert_eq!(
            diff(&before, &after),
            [
                Event::FileRemoved {
                    name: "gone".into()
                },
                Event::FileAdded {
                    name: "grows".into(),
                    size: 9,
                    modified: 2
                },
                Event::FileAdded {
                    name: "new".into(),
                    size: 5,
                    modified: 3
                },
            ]
        );
    }

    #[test]
    fn diff_of_identical_snapshots_is_empty() {
        let s = snap(&[entry("a", 1, 1)]);
        assert!(diff(&s, &s).is_empty());
        assert!(diff(&Snapshot::new(), &Snapshot::new()).is_empty());
    }

    #[test]
    fn a_rename_is_a_removal_and_an_addition() {
        let before = snap(&[entry("old.txt", 3, 1)]);
        let after = snap(&[entry("new.txt", 3, 1)]);
        let events = diff(&before, &after);
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], Event::FileRemoved { name } if name == "old.txt"));
        assert!(matches!(&events[1], Event::FileAdded { name, .. } if name == "new.txt"));
    }

    fn event(kind: EventKind, paths: &[&str]) -> notify::Event {
        let mut e = notify::Event::new(kind);
        e.paths = paths.iter().map(PathBuf::from).collect();
        e
    }

    #[test]
    fn upload_temp_files_and_reads_are_ignored() {
        let write = EventKind::Modify(ModifyKind::Any);
        assert!(!is_relevant(&event(
            write,
            &["/s/a.mp4.beam-1234abcd.part"]
        )));
        assert!(is_relevant(&event(write, &["/s/a.mp4"])));
        // Rename from .part to the final name touches a real name.
        assert!(is_relevant(&event(
            EventKind::Modify(ModifyKind::Any),
            &["/s/a.mp4.beam-1234abcd.part", "/s/a.mp4"]
        )));
        assert!(is_relevant(&event(
            EventKind::Create(CreateKind::File),
            &["/s/b.txt"]
        )));
        assert!(!is_relevant(&event(
            EventKind::Access(AccessKind::Read),
            &["/s/b.txt"]
        )));
        assert!(is_relevant(&event(
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            &["/s/b.txt"]
        )));
        assert!(is_relevant(&event(EventKind::Other, &[])));
    }
}
