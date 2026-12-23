//! Watcher implementation for Darwin's FSEvents API
//!
//! The FSEvents API provides a mechanism to notify clients about directories they ought to re-scan
//! in order to keep their internal data structures up-to-date with respect to the true state of
//! the file system. (For example, when files or directories are created, modified, or removed.) It
//! sends these notifications "in bulk", possibly notifying the client of changes to several
//! directories in a single callback.
//!
//! For more information see the [FSEvents API reference][ref].
//!
//! TODO: document event translation
//!
//! [ref]: https://developer.apple.com/library/mac/documentation/Darwin/Reference/FSEvents_Ref/

#![allow(non_upper_case_globals, dead_code)]

use crate::consolidating_path_trie::FseventPathTrie;
use crate::filter::{EntryKind, IgnoreFilter};
use crate::{
    Config, Error, ErrorKind, EventHandler, PathsMut, Result, Sender, WatchMode, Watcher, unbounded,
};
use crate::{TargetMode, event::*};
use objc2_core_foundation as cf;
use objc2_core_services as fs;
use rustc_hash::FxBuildHasher;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, OsStr};
use std::fmt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

bitflags::bitflags! {
  #[repr(C)]
  #[derive(Clone, Debug)]
  struct StreamFlags: u32 {
    const NONE = fs::kFSEventStreamEventFlagNone;
    const MUST_SCAN_SUBDIRS = fs::kFSEventStreamEventFlagMustScanSubDirs;
    const USER_DROPPED = fs::kFSEventStreamEventFlagUserDropped;
    const KERNEL_DROPPED = fs::kFSEventStreamEventFlagKernelDropped;
    const IDS_WRAPPED = fs::kFSEventStreamEventFlagEventIdsWrapped;
    const HISTORY_DONE = fs::kFSEventStreamEventFlagHistoryDone;
    const ROOT_CHANGED = fs::kFSEventStreamEventFlagRootChanged;
    const MOUNT = fs::kFSEventStreamEventFlagMount;
    const UNMOUNT = fs::kFSEventStreamEventFlagUnmount;
    const ITEM_CREATED = fs::kFSEventStreamEventFlagItemCreated;
    const ITEM_REMOVED = fs::kFSEventStreamEventFlagItemRemoved;
    const INODE_META_MOD = fs::kFSEventStreamEventFlagItemInodeMetaMod;
    const ITEM_RENAMED = fs::kFSEventStreamEventFlagItemRenamed;
    const ITEM_MODIFIED = fs::kFSEventStreamEventFlagItemModified;
    const FINDER_INFO_MOD = fs::kFSEventStreamEventFlagItemFinderInfoMod;
    const ITEM_CHANGE_OWNER = fs::kFSEventStreamEventFlagItemChangeOwner;
    const ITEM_XATTR_MOD = fs::kFSEventStreamEventFlagItemXattrMod;
    const IS_FILE = fs::kFSEventStreamEventFlagItemIsFile;
    const IS_DIR = fs::kFSEventStreamEventFlagItemIsDir;
    const IS_SYMLINK = fs::kFSEventStreamEventFlagItemIsSymlink;
    const OWN_EVENT = fs::kFSEventStreamEventFlagOwnEvent;
    const IS_HARDLINK = fs::kFSEventStreamEventFlagItemIsHardlink;
    const IS_LAST_HARDLINK = fs::kFSEventStreamEventFlagItemIsLastHardlink;
    const ITEM_CLONED = fs::kFSEventStreamEventFlagItemCloned;
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Watch {
    recursive: bool,
    stream_path: PathBuf,
}

type Watches = HashMap<PathBuf, Watch, FxBuildHasher>;

#[derive(Debug)]
enum WatchChange {
    Set(PathBuf, Watch),
    Remove(PathBuf),
}

struct WatchUpdate {
    changes: Vec<WatchChange>,
    applied: Sender<()>,
}

#[derive(Debug)]
struct WatchRunLoop {
    runloop: cf::CFRetained<cf::CFRunLoop>,
    source: cf::CFRetained<cf::CFRunLoopSource>,
    context: NonNull<StreamContextInfo>,
}

// The caller uses Core Foundation's thread-safe run-loop signaling APIs. The
// context is accessed only on the thread that owns the run loop.
// https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/Multithreading/ThreadSafetySummary/ThreadSafetySummary.html
unsafe impl Send for WatchRunLoop {}

impl WatchRunLoop {
    // The source borrows context until it is invalidated on this thread.
    unsafe fn new(context: NonNull<StreamContextInfo>) -> Result<Self> {
        let mut source_context = cf::CFRunLoopSourceContext {
            version: 0,
            info: context.as_ptr().cast::<libc::c_void>(),
            retain: None,
            release: None,
            copyDescription: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: Some(apply_watch_updates),
        };
        let source = unsafe {
            cf::CFRunLoopSource::new(cf::kCFAllocatorDefault, 0, &raw mut source_context)
        }
        .ok_or_else(|| Error::generic("unable to create watch update source"))?;
        // CFRunLoop::current() returns None only in OOM situations.
        let runloop = cf::CFRunLoop::current().unwrap();
        Ok(Self {
            runloop,
            source,
            context,
        })
    }
}

#[derive(Debug)]
struct RunningStream {
    watch_runloop: WatchRunLoop,
    thread: thread::JoinHandle<()>,
    updates: Sender<WatchUpdate>,
}

impl RunningStream {
    fn update_watches(&self, changes: Vec<WatchChange>) -> Result<()> {
        if self.thread.thread().id() == thread::current().id() {
            // A handler running on this thread can change a covered watch.
            // Apply it here because the run loop cannot process another source
            // until the handler returns.
            let context = unsafe { self.watch_runloop.context.as_ref() };
            context.apply_watch_changes(changes);
            return Ok(());
        }

        let (applied, result) = unbounded();
        self.updates.send(WatchUpdate { changes, applied })?;
        self.watch_runloop.source.signal();
        self.watch_runloop.runloop.wake_up();
        result
            .recv()
            .map_err(|_| Error::generic("FSEvents thread stopped before applying watch changes"))
    }
}

/// FSEvents-based `Watcher` implementation
pub struct FsEventWatcher {
    stream_paths: HashSet<PathBuf, FxBuildHasher>,
    requested_paths: FseventPathTrie,
    since_when: fs::FSEventStreamEventId,
    latency: cf::CFTimeInterval,
    flags: fs::FSEventStreamCreateFlags,
    event_handler: Arc<Mutex<dyn EventHandler>>,
    runloop: Option<RunningStream>,
    watches: Watches,
    watch_changes: Vec<WatchChange>,
    /// Whether a watch edit requires checking the native roots again.
    stream_paths_changed: bool,
    max_fsevent_paths: usize,
    ignore_filter: IgnoreFilter,
}

// FSEvents applies the path limit across live streams, so all watcher instances
// in this process must share the same count.
static ACTIVE_FSEVENTS_PATHS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct FseventsPathReservation {
    active_paths: &'static AtomicUsize,
    path_count: usize,
}

impl FseventsPathReservation {
    fn acquire(
        active_paths: &'static AtomicUsize,
        path_count: usize,
        budget: usize,
    ) -> std::result::Result<Self, usize> {
        active_paths
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |active_path_count| {
                active_path_count
                    .checked_add(path_count)
                    .filter(|&combined_path_count| combined_path_count <= budget)
            })
            .map(|_| Self {
                active_paths,
                path_count,
            })
    }
}

impl Drop for FseventsPathReservation {
    fn drop(&mut self) {
        let previous = self
            .active_paths
            .fetch_sub(self.path_count, Ordering::Relaxed);
        debug_assert!(previous >= self.path_count);
    }
}

impl fmt::Debug for FsEventWatcher {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("FsEventWatcher")
            .field("stream_paths", &self.stream_paths)
            .field("requested_paths", &self.requested_paths)
            .field("since_when", &self.since_when)
            .field("latency", &self.latency)
            .field("flags", &self.flags)
            .field("event_handler", &Arc::as_ptr(&self.event_handler))
            .field("runloop", &self.runloop)
            .field("watches", &self.watches)
            .field("watch_changes", &self.watch_changes)
            .field("stream_paths_changed", &self.stream_paths_changed)
            .field("max_fsevent_paths", &self.max_fsevent_paths)
            .field("ignore_filter", &self.ignore_filter)
            .finish()
    }
}

// Run-loop signaling and watch changes are only accessible through `&mut self`.
unsafe impl Sync for FsEventWatcher {}

#[expect(clippy::too_many_lines)]
fn translate_flags(flags: &StreamFlags, precise: bool, root_path_exists: bool) -> Vec<Event> {
    let mut evs = Vec::new();
    translate_flags_with(flags, precise, root_path_exists, |ev| evs.push(ev));
    evs
}

// Keep this in sync with `translate_flags_with`; the callback uses it to avoid path clones.
fn translated_event_count(flags: &StreamFlags, precise: bool) -> usize {
    if flags.contains(StreamFlags::HISTORY_DONE) {
        return 0;
    }

    let mut count = usize::from(flags.contains(StreamFlags::MUST_SCAN_SUBDIRS));
    if !precise {
        return count + 1;
    }

    let root_changed = flags.contains(StreamFlags::ROOT_CHANGED);
    count += usize::from(root_changed);
    count += usize::from(flags.contains(StreamFlags::MOUNT));
    count += usize::from(flags.contains(StreamFlags::UNMOUNT));
    count += usize::from(flags.contains(StreamFlags::ITEM_CREATED));
    count += usize::from(flags.contains(StreamFlags::ITEM_RENAMED) && !root_changed);
    count += usize::from(flags.contains(StreamFlags::INODE_META_MOD));
    count += usize::from(flags.contains(StreamFlags::FINDER_INFO_MOD));
    count += usize::from(flags.contains(StreamFlags::ITEM_CHANGE_OWNER));
    count += usize::from(flags.contains(StreamFlags::ITEM_XATTR_MOD));
    count += usize::from(flags.contains(StreamFlags::ITEM_MODIFIED));
    count += usize::from(flags.contains(StreamFlags::ITEM_REMOVED) && !root_changed);
    count
}

fn translate_flags_with(
    flags: &StreamFlags,
    precise: bool,
    root_path_exists: bool,
    mut emit: impl FnMut(Event),
) {
    // «Denotes a sentinel event sent to mark the end of the "historical" events
    // sent as a result of specifying a `sinceWhen` value in the FSEvents.Create
    // call that created this event stream. After invoking the client's callback
    // with all the "historical" events that occurred before now, the client's
    // callback will be invoked with an event where the HistoryDone flag is set.
    // The client should ignore the path supplied in this callback.»
    // — https://www.mbsplugins.eu/FSEventsNextEvent.shtml
    //
    // As a result, we just stop processing here and return an empty vec, which
    // will ignore this completely and not emit any Events whatsoever.
    if flags.contains(StreamFlags::HISTORY_DONE) {
        return;
    }

    // `ITEM_CLONED` can be present alongside other flags (including create/modify/remove).
    // Preserve any existing `info` (like "root changed"), but annotate otherwise so downstream
    // can detect and filter clone-related events. See https://github.com/notify-rs/notify/issues/465.
    let clone_related = precise && flags.contains(StreamFlags::ITEM_CLONED);
    let own_process_id = if precise && flags.contains(StreamFlags::OWN_EVENT) {
        Some(std::process::id())
    } else {
        None
    };

    let mut emit_event = |mut ev: Event| {
        if clone_related && ev.info().is_none() {
            ev.attrs.set_info("is: clone");
        }
        if let Some(process_id) = own_process_id {
            ev.attrs.set_process_id(process_id);
        }
        emit(ev);
    };

    // FSEvents provides two possible hints as to why events were dropped,
    // however documentation on what those mean is scant, so we just pass them
    // through in the info attr field. The intent is clear enough, and the
    // additional information is provided if the user wants it.
    if flags.contains(StreamFlags::MUST_SCAN_SUBDIRS) {
        let e = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        emit_event(if flags.contains(StreamFlags::USER_DROPPED) {
            e.set_info("rescan: user dropped")
        } else if flags.contains(StreamFlags::KERNEL_DROPPED) {
            e.set_info("rescan: kernel dropped")
        } else {
            e
        });
    }

    // In imprecise mode, let's not even bother parsing the kind of the event
    // except for the above very special events.
    if !precise {
        emit(Event::new(EventKind::Any));
        return;
    }

    // A watched root changed (renamed or removed). If the flags provide a hint,
    // prefer that over guessing. Otherwise, treat it as a removal to avoid
    // misclassifying a delete as a rename.
    let root_changed = flags.contains(StreamFlags::ROOT_CHANGED);
    if root_changed {
        let kind = if flags.contains(StreamFlags::ITEM_REMOVED) {
            if flags.contains(StreamFlags::IS_DIR) {
                EventKind::Remove(RemoveKind::Folder)
            } else if flags.contains(StreamFlags::IS_FILE) {
                EventKind::Remove(RemoveKind::File)
            } else {
                EventKind::Remove(RemoveKind::Any)
            }
        } else if flags.contains(StreamFlags::ITEM_RENAMED) {
            EventKind::Modify(ModifyKind::Name(RenameMode::From))
        } else {
            EventKind::Remove(RemoveKind::Any)
        };

        // When ROOT_CHANGED fires but the path still exists on disk, the
        // remove is spurious (e.g. creating a previously non-existent watched
        // path, or recreating a deleted one).
        if !kind.is_remove() || !root_path_exists {
            emit_event(Event::new(kind).set_info("root changed"));
        }
    }

    // A path was mounted at the event path; we treat that as a create.
    if flags.contains(StreamFlags::MOUNT) {
        emit_event(Event::new(EventKind::Create(CreateKind::Other)).set_info("mount"));
    }

    // A path was unmounted at the event path; we treat that as a remove.
    if flags.contains(StreamFlags::UNMOUNT) {
        emit_event(Event::new(EventKind::Remove(RemoveKind::Other)).set_info("mount"));
    }

    if flags.contains(StreamFlags::ITEM_CREATED) {
        emit_event(if flags.contains(StreamFlags::IS_DIR) {
            Event::new(EventKind::Create(CreateKind::Folder))
        } else if flags.contains(StreamFlags::IS_FILE) {
            Event::new(EventKind::Create(CreateKind::File))
        } else {
            let e = Event::new(EventKind::Create(CreateKind::Other));
            if flags.contains(StreamFlags::IS_SYMLINK) {
                e.set_info("is: symlink")
            } else if flags.contains(StreamFlags::IS_HARDLINK) {
                e.set_info("is: hardlink")
            } else if flags.contains(StreamFlags::ITEM_CLONED) {
                e.set_info("is: clone")
            } else {
                Event::new(EventKind::Create(CreateKind::Any))
            }
        });
    }

    // FSEvents provides no mechanism to associate the old and new sides of a
    // rename event.
    // Avoid emitting duplicate events around a root change by checking `root_changed`.
    if flags.contains(StreamFlags::ITEM_RENAMED) && !root_changed {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Name(
            RenameMode::Any,
        ))));
    }

    // This is only described as "metadata changed", but it may be that it's
    // only emitted for some more precise subset of events... if so, will need
    // amending, but for now we have an Any-shaped bucket to put it in.
    if flags.contains(StreamFlags::INODE_META_MOD) {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Any,
        ))));
    }

    if flags.contains(StreamFlags::FINDER_INFO_MOD) {
        emit_event(
            Event::new(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Other)))
                .set_info("meta: finder info"),
        );
    }

    if flags.contains(StreamFlags::ITEM_CHANGE_OWNER) {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Ownership,
        ))));
    }

    if flags.contains(StreamFlags::ITEM_XATTR_MOD) {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Extended,
        ))));
    }

    // This is specifically described as a data change, which we take to mean
    // is a content change.
    if flags.contains(StreamFlags::ITEM_MODIFIED) {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Data(
            DataChange::Content,
        ))));
    }

    // Avoid emitting duplicate events around a root change by checking `root_changed`.
    if flags.contains(StreamFlags::ITEM_REMOVED) && !root_changed {
        emit_event(if flags.contains(StreamFlags::IS_DIR) {
            Event::new(EventKind::Remove(RemoveKind::Folder))
        } else if flags.contains(StreamFlags::IS_FILE) {
            Event::new(EventKind::Remove(RemoveKind::File))
        } else {
            let e = Event::new(EventKind::Remove(RemoveKind::Other));
            if flags.contains(StreamFlags::IS_SYMLINK) {
                e.set_info("is: symlink")
            } else if flags.contains(StreamFlags::IS_HARDLINK) {
                e.set_info("is: hardlink")
            } else if flags.contains(StreamFlags::ITEM_CLONED) {
                e.set_info("is: clone")
            } else {
                Event::new(EventKind::Remove(RemoveKind::Any))
            }
        });
    }
}

struct StreamContextInfo {
    event_handler: Arc<Mutex<dyn EventHandler>>,
    watches: RefCell<Watches>,
    updates: crate::Receiver<WatchUpdate>,
    ignore_filter: IgnoreFilter,
}

impl StreamContextInfo {
    fn apply_watch_changes(&self, changes: Vec<WatchChange>) {
        let mut watches = self.watches.borrow_mut();
        for change in changes {
            match change {
                WatchChange::Set(path, watch) => {
                    watches.insert(path, watch);
                }
                WatchChange::Remove(path) => {
                    watches.remove(&path);
                }
            }
        }
    }

    fn emit_events(&self, path: &Path, flags: &StreamFlags, mut emit: impl FnMut(&Path, Event)) {
        // A stream watching a parent reports root changes and dropped events for that
        // directory. Forward those notifications to the files that use its coverage.
        let inherited = flags.clone().intersection(
            StreamFlags::ROOT_CHANGED
                | StreamFlags::MUST_SCAN_SUBDIRS
                | StreamFlags::USER_DROPPED
                | StreamFlags::KERNEL_DROPPED
                | StreamFlags::HISTORY_DONE
                | StreamFlags::OWN_EVENT,
        );
        let (watched, files) = {
            let watches = self.watches.borrow();
            let watched = path.ancestors().enumerate().any(|(depth, ancestor)| {
                watches
                    .get(ancestor)
                    .is_some_and(|watch| depth <= 1 || watch.recursive)
            });
            let files = if inherited
                .intersects(StreamFlags::ROOT_CHANGED | StreamFlags::MUST_SCAN_SUBDIRS)
            {
                watches
                    .iter()
                    .filter(|(file, watch)| {
                        *file != &watch.stream_path && watch.stream_path.starts_with(path)
                    })
                    .map(|(file, _)| file.clone())
                    .collect()
            } else {
                Vec::new()
            };
            (watched, files)
        };

        // Release the borrow before calling user code, which can update watches.
        for file in files {
            if !self.ignore_filter.is_ignored(&file, EntryKind::File) {
                let exists = inherited.contains(StreamFlags::ROOT_CHANGED) && file.exists();
                translate_flags_with(&inherited, true, exists, |event| emit(&file, event));
            }
        }

        if !watched || translated_event_count(flags, true) == 0 {
            return;
        }
        // FSEvents cannot skip ignored paths, so drop their events here
        let kind = if flags.contains(StreamFlags::IS_DIR) {
            EntryKind::Dir
        } else if flags.intersects(StreamFlags::IS_FILE | StreamFlags::IS_SYMLINK) {
            EntryKind::File
        } else {
            EntryKind::Unknown
        };
        if !self.ignore_filter.is_ignored(path, kind) {
            tracing::trace!(?path, ?flags, "FSEvent event received");
            let exists = flags.contains(StreamFlags::ROOT_CHANGED) && path.exists();
            translate_flags_with(flags, true, exists, |event| emit(path, event));
        }
    }
}

unsafe extern "C-unwind" fn apply_watch_updates(info: *mut libc::c_void) {
    // The context stays alive on this thread until the source is invalidated.
    let context = unsafe { &*info.cast::<StreamContextInfo>() };
    for update in context.updates.try_iter() {
        context.apply_watch_changes(update.changes);
        let _ = update.applied.send(());
    }
}

struct FsEventPathsMut<'a> {
    watcher: &'a mut FsEventWatcher,
}
impl<'a> FsEventPathsMut<'a> {
    fn new(watcher: &'a mut FsEventWatcher) -> Self {
        Self { watcher }
    }
}
impl PathsMut for FsEventPathsMut<'_> {
    #[tracing::instrument(level = "debug", skip(self))]
    fn add(&mut self, path: &Path, watch_mode: WatchMode) -> Result<()> {
        self.watcher.append_path(path, watch_mode)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn remove(&mut self, path: &Path) -> Result<()> {
        self.watcher.remove_path(path)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn commit(self: Box<Self>) -> Result<()> {
        self.watcher.sync_stream()
    }
}

impl FsEventWatcher {
    fn from_event_handler(
        event_handler: Arc<Mutex<dyn EventHandler>>,
        max_fsevent_paths: usize,
        ignore_filter: IgnoreFilter,
    ) -> Self {
        FsEventWatcher {
            stream_paths: HashSet::default(),
            requested_paths: FseventPathTrie::new(),
            since_when: fs::kFSEventStreamEventIdSinceNow,
            latency: 0.0,
            flags: fs::kFSEventStreamCreateFlagFileEvents
                | fs::kFSEventStreamCreateFlagNoDefer
                | fs::kFSEventStreamCreateFlagWatchRoot,
            event_handler,
            runloop: None,
            watches: Watches::default(),
            watch_changes: Vec::new(),
            stream_paths_changed: false,
            max_fsevent_paths,
            ignore_filter,
        }
    }

    fn watch_inner(&mut self, path: &Path, watch_mode: WatchMode) -> Result<()> {
        self.append_path(path, watch_mode)?;
        self.sync_stream()
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        self.remove_path(path)?;
        self.sync_stream()
    }

    /// Restart only when the stream's coverage changes, since restarts can drop events.
    fn sync_stream(&mut self) -> Result<()> {
        if self.stream_paths_changed {
            let paths = self.requested_paths.stream_paths(self.max_fsevent_paths);
            let same_roots = paths.len() == self.stream_paths.len()
                && paths.iter().all(|path| self.stream_paths.contains(path));
            if !same_roots {
                self.stop();
                self.stream_paths.clear();
                if !paths.is_empty() {
                    self.run(paths)?;
                }
                self.watch_changes.clear();
            }
            self.stream_paths_changed = false;
        }

        if !self.watch_changes.is_empty() {
            let changes = std::mem::take(&mut self.watch_changes);
            if let Some(stream) = &self.runloop
                && let Err(error) = stream.update_watches(changes)
            {
                self.stop();
                self.stream_paths.clear();
                self.stream_paths_changed = true;
                return Err(error);
            }
        }
        Ok(())
    }

    #[inline]
    fn is_running(&self) -> bool {
        self.runloop.is_some()
    }

    fn stop(&mut self) {
        if let Some(stream) = self.runloop.take() {
            let runloop = &stream.watch_runloop.runloop;
            while !stream.thread.is_finished() && !runloop.is_waiting() {
                thread::yield_now();
            }

            runloop.stop();

            // Wait for the thread to shut down.
            stream.thread.join().expect("thread to shut down");
        }
    }

    fn remove_path(&mut self, path: &Path) -> Result<()> {
        let p = if let Ok(canonicalized_path) = path.canonicalize() {
            canonicalized_path
        } else {
            path.to_owned()
        };
        match self.watches.remove(&p) {
            Some(watch) => {
                let last_request = self.requested_paths.remove(&watch.stream_path);
                self.stream_paths_changed |= last_request || !self.is_running();
                if self.is_running() {
                    self.watch_changes.push(WatchChange::Remove(p));
                }
                Ok(())
            }
            // an ignored path is never watched, so unwatching it is not an error
            None if self.ignore_filter.is_path_ignored(&p) => Ok(()),
            None => Err(Error::watch_not_found()),
        }
    }

    // https://github.com/thibaudgg/rb-fsevent/blob/master/ext/fsevent_watch/main.c
    fn append_path(&mut self, path: &Path, watch_mode: WatchMode) -> Result<()> {
        let canonical_path = path
            .to_path_buf()
            .canonicalize()
            .unwrap_or(path.to_path_buf());

        // an ignored path is not watched
        if self.ignore_filter.is_path_ignored(&canonical_path) {
            return Ok(());
        }

        if (watch_mode.target_mode != TargetMode::TrackPath && !path.exists())
            || path == Path::new("")
        {
            return Err(Error::path_not_found().add_path(path.into()));
        }

        let stream_path = if self.max_fsevent_paths != 0
            && watch_mode.target_mode == TargetMode::TrackPath
            && canonical_path.is_file()
        {
            canonical_path.parent().unwrap_or(&canonical_path)
        } else {
            &canonical_path
        };
        let covered = stream_path
            .ancestors()
            .any(|ancestor| self.stream_paths.contains(ancestor));
        let watch = Watch {
            recursive: watch_mode.recursive_mode.is_recursive(),
            stream_path: stream_path.to_owned(),
        };
        let previous = self.watches.get(&canonical_path);
        self.stream_paths_changed |= !covered;
        if previous == Some(&watch) {
            return Ok(());
        }
        if previous.is_none_or(|previous| previous.stream_path != watch.stream_path) {
            if let Some(previous) = previous {
                self.stream_paths_changed |= self.requested_paths.remove(&previous.stream_path);
            }
            self.requested_paths.add(&watch.stream_path);
        }
        if self.is_running() {
            self.watch_changes
                .push(WatchChange::Set(canonical_path.clone(), watch.clone()));
        }
        self.watches.insert(canonical_path, watch);
        Ok(())
    }

    fn run(&mut self, stream_paths: Vec<PathBuf>) -> Result<()> {
        // Over roughly RLIMIT_NOFILE/10 paths across all live streams, FSEvents
        // closes fd 0, which this process owns. The corruption then surfaces as
        // EBADF on unrelated files.
        let path_count = stream_paths.len();
        let budget = fsevents_path_budget().unwrap_or(usize::MAX);
        let path_reservation =
            match FseventsPathReservation::acquire(&ACTIVE_FSEVENTS_PATHS, path_count, budget) {
                Ok(reservation) => reservation,
                Err(active_path_count) => {
                    let combined_path_count = active_path_count.saturating_add(path_count);
                    tracing::error!(
                        "refusing FSEvents stream: {combined_path_count} active paths exceed the \
                         safe limit of {budget}. Raise RLIMIT_NOFILE, watch fewer paths, or use \
                         macos_kqueue."
                    );
                    return Err(Error::new(ErrorKind::MaxFilesWatch));
                }
            };

        let (update_tx, updates) = unbounded();
        // Seed the new stream with the current watches before it can deliver events.
        let context = Box::new(StreamContextInfo {
            event_handler: Arc::clone(&self.event_handler),
            watches: RefCell::new(self.watches.clone()),
            updates,
            ignore_filter: self.ignore_filter.clone(),
        });
        let since_when = self.since_when;
        let latency = self.latency;
        let flags = self.flags;
        let (rl_tx, rl_rx) = unbounded();

        let thread_handle = thread::Builder::new()
            .name("notify-rs fsevents loop".to_string())
            .spawn(move || {
                // Keep the shared path count reserved until this stream is released.
                let _path_reservation = path_reservation;
                let context_ptr = NonNull::from(context.as_ref());
                let info = context_ptr.as_ptr().cast::<libc::c_void>();

                let paths = cf::CFMutableArray::<cf::CFString>::empty();
                tracing::debug!(?stream_paths, "Starting FSEvents stream");
                for path in &stream_paths {
                    paths.append(&cf::CFString::from_str(&path.to_string_lossy()));
                }

                unsafe {
                    let mode = cf::kCFRunLoopDefaultMode.unwrap();

                    // The FSEvents callback and watch update source both borrow the context.
                    // The run-loop thread owns it until both sources are invalidated.
                    let watch_runloop = match WatchRunLoop::new(context_ptr) {
                        Ok(runloop) => runloop,
                        Err(error) => {
                            let _ = rl_tx.send(Err(error));
                            return;
                        }
                    };

                    let mut stream_context = fs::FSEventStreamContext {
                        version: 0,
                        info,
                        retain: None,
                        release: None,
                        copyDescription: None,
                    };
                    let stream = fs::FSEventStreamCreate(
                        cf::kCFAllocatorDefault,
                        Some(callback),
                        &raw mut stream_context,
                        paths.as_opaque(),
                        since_when,
                        latency,
                        flags,
                    );

                    #[expect(deprecated)]
                    fs::FSEventStreamScheduleWithRunLoop(stream, &watch_runloop.runloop, mode);
                    if !fs::FSEventStreamStart(stream) {
                        fs::FSEventStreamInvalidate(stream);
                        fs::FSEventStreamRelease(stream);
                        let _ = rl_tx.send(Err(Error::generic("unable to start FSEvent stream")));
                        return;
                    }

                    let source = watch_runloop.source.clone();
                    watch_runloop.runloop.add_source(Some(&source), Some(mode));
                    if rl_tx.send(Ok((watch_runloop, stream_paths))).is_ok() {
                        // stop() calls CFRunLoopStop when replacing or dropping this stream.
                        cf::CFRunLoop::run();
                    }
                    source.invalidate();

                    stop_fsevent_stream(stream);
                }
            })?;
        // Wait for the worker to start the stream and send its run loop.
        let (watch_runloop, stream_paths) = rl_rx
            .recv()
            .map_err(|_| Error::generic("FSEvents thread stopped before starting the stream"))??;
        self.runloop = Some(RunningStream {
            watch_runloop,
            thread: thread_handle,
            updates: update_tx,
        });
        self.stream_paths.extend(stream_paths);

        Ok(())
    }

    fn configure_raw_mode(_config: Config, tx: &Sender<Result<bool>>) {
        tx.send(Ok(false))
            .expect("configuration channel disconnect");
    }
}

// Call on the owner thread after its run loop exits.
unsafe fn stop_fsevent_stream(stream: fs::FSEventStreamRef) {
    unsafe {
        fs::FSEventStreamStop(stream);
        // There are edge-cases, when many events are pending,
        // despite the stream being stopped, that the stream's
        // associated callback will be invoked. Purging events
        // is intended to prevent this.
        let event_id = fs::FSEventsGetCurrentEventId();
        let device = fs::FSEventStreamGetDeviceBeingWatched(stream);
        if !fs::FSEventsPurgeEventsForDeviceUpToEventId(device, event_id) {
            tracing::error!(
                "FSEventsPurgeEventsForDeviceUpToEventId failed for device {device}, event id {event_id}",
            );
        }
        fs::FSEventStreamInvalidate(stream);
        fs::FSEventStreamRelease(stream);
    }
}

// A twelfth rather than a tenth: the edge also shifts with how many descriptors
// the process already holds.
fn fsevents_path_budget() -> Option<usize> {
    let mut limit = unsafe { std::mem::zeroed::<libc::rlimit>() };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return None;
    }
    let soft = usize::try_from(limit.rlim_cur).ok()?;
    Some(soft / 12)
}

extern "C-unwind" fn callback(
    stream_ref: fs::ConstFSEventStreamRef,
    info: *mut libc::c_void,
    num_events: libc::size_t,                          // size_t numEvents
    event_paths: NonNull<libc::c_void>,                // void *eventPaths
    event_flags: NonNull<fs::FSEventStreamEventFlags>, // const FSEventStreamEventFlags eventFlags[]
    event_ids: NonNull<fs::FSEventStreamEventId>,      // const FSEventStreamEventId eventIds[]
) {
    // Never unwind into CoreServices; if something goes wrong, drop the events and log.
    // This also protects against panics from user-provided `EventHandler` implementations.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        callback_impl(
            stream_ref,
            info,
            num_events,
            event_paths,
            event_flags,
            event_ids,
        );
    }))
    .map_err(|_| {
        tracing::error!("panic in FSEvents callback; dropping pending events");
    });
}

unsafe fn callback_impl(
    _stream_ref: fs::ConstFSEventStreamRef,
    info: *mut libc::c_void,
    num_events: libc::size_t,                          // size_t numEvents
    event_paths: NonNull<libc::c_void>,                // void *eventPaths
    event_flags: NonNull<fs::FSEventStreamEventFlags>, // const FSEventStreamEventFlags eventFlags[]
    _event_ids: NonNull<fs::FSEventStreamEventId>,     // const FSEventStreamEventId eventIds[]
) {
    let event_paths = event_paths.as_ptr() as *const *const libc::c_char;
    let info = unsafe { &*info.cast::<StreamContextInfo>() };
    let mut event_handler_guard = None;

    for p in 0..num_events {
        // Paths are not guaranteed to be valid UTF-8 (e.g. NFS); keep them as raw bytes.
        let path = unsafe { CStr::from_ptr(*event_paths.add(p)) };
        let path = Path::new(OsStr::from_bytes(path.to_bytes()));

        let raw_flag = unsafe { *event_flags.as_ptr().add(p) };
        let flag = StreamFlags::from_bits_truncate(raw_flag);
        let unknown_bits = raw_flag & !StreamFlags::all().bits();
        if unknown_bits != 0 {
            // `FSEventStreamEventFlags` is an extensible bitfield; tolerate future flags.
            tracing::trace!("unknown FSEventStreamEventFlags bits: 0x{unknown_bits:08x}");
        }

        tracing::trace!(
            target = "rolldown-notify::fsevent::details",
            ?path,
            ?flag,
            "FSEvent raw event received"
        );

        info.emit_events(path, &flag, |path, mut ev| {
            ev.paths.push(path.to_path_buf());

            let event_handler =
                event_handler_guard.get_or_insert_with(|| match info.event_handler.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                });
            // Protect against panicking event handlers, which would otherwise unwind into
            // the CoreServices callback.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                event_handler.handle_event(Ok(ev));
            }))
            .map_err(|_| {
                tracing::error!("panic in FSEvents event handler; dropping event");
            });
        });
    }
}

impl Watcher for FsEventWatcher {
    /// Create a new watcher.
    #[tracing::instrument(level = "debug", skip(event_handler))]
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        Ok(Self::from_event_handler(
            Arc::new(Mutex::new(event_handler)),
            config.max_fsevent_paths(),
            config.ignored().clone(),
        ))
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn watch(&mut self, path: &Path, watch_mode: WatchMode) -> Result<()> {
        self.watch_inner(path, watch_mode)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn paths_mut<'me>(&'me mut self) -> Box<dyn PathsMut + 'me> {
        Box::new(FsEventPathsMut::new(self))
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.unwatch_inner(path)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn configure(&mut self, config: Config) -> Result<bool> {
        let (tx, rx) = unbounded();
        Self::configure_raw_mode(config, &tx);
        rx.recv()?
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::Fsevent
    }
}

impl Drop for FsEventWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::{ErrorKind, RecursiveMode, TargetMode};

    use super::*;
    use crate::test::*;

    fn watcher() -> (TestWatcher<FsEventWatcher>, Receiver) {
        channel()
    }

    fn ignoring_watcher() -> (TestWatcher<FsEventWatcher>, Receiver) {
        ignoring_channel()
    }

    // Every stream runs on a new thread, so the thread ID identifies the stream.
    fn stream_thread(watcher: &TestWatcher<FsEventWatcher>) -> Option<thread::ThreadId> {
        let stream = watcher.watcher.runloop.as_ref()?;
        Some(stream.thread.thread().id())
    }

    #[test]
    fn ignored_path_does_not_restart_the_stream() {
        let tmpdir = testdir();
        let root = tmpdir.path();
        let ignored = root.join("node_modules");
        let src = root.join("src");
        std::fs::create_dir(&ignored).expect("create dir");
        std::fs::create_dir(&src).expect("create dir");

        let (mut watcher, _rx) = ignoring_watcher();
        watcher.watch_recursively(root);
        let stream = stream_thread(&watcher);
        assert!(stream.is_some());

        watcher.watch_recursively(&ignored);
        watcher.watcher.unwatch(&ignored).expect("unwatch");
        let mut paths = watcher.watcher.paths_mut();
        paths.add(&ignored, WatchMode::recursive()).expect("add");
        paths.remove(&ignored).expect("remove");
        paths.commit().expect("commit");
        assert_eq!(stream_thread(&watcher), stream);

        watcher.watch_recursively(&src);
        assert_eq!(stream_thread(&watcher), stream);
    }

    #[test]
    fn file_watches_reuse_directory_stream() {
        let tmpdir = testdir();
        let root = tmpdir.path();
        let first = root.join("first");
        let second = root.join("second");
        let unwatched = root.join("unwatched");
        for path in [&first, &second, &unwatched] {
            std::fs::write(path, "before").expect("create file");
        }

        let (mut watcher, mut rx) = watcher();
        watcher.watch_recursively(&first);
        let stream = stream_thread(&watcher);
        assert!(stream.is_some());
        assert_eq!(watcher.watcher.stream_paths.len(), 1);
        assert!(watcher.watcher.stream_paths.contains(root));

        watcher.watch_recursively(&second);
        watcher.watch_recursively(&first);
        assert_eq!(stream_thread(&watcher), stream);
        std::fs::write(&unwatched, "ignored").expect("write unwatched file");
        std::fs::write(&second, "after").expect("write newly watched file");
        let events: Vec<_> = rx.iter().collect();
        assert!(events.iter().any(|event| event.paths.contains(&second)));
        assert!(events.iter().all(|event| !event.paths.contains(&unwatched)));

        let mut paths = watcher.watcher.paths_mut();
        paths.remove(&second).expect("remove");
        paths.add(&unwatched, WatchMode::recursive()).expect("add");
        paths.commit().expect("commit");
        assert_eq!(stream_thread(&watcher), stream);
        std::fs::write(&second, "ignored").expect("write removed file");
        std::fs::write(&unwatched, "now watched").expect("write newly watched file");
        let events: Vec<_> = rx.iter().collect();
        assert!(events.iter().any(|event| event.paths.contains(&unwatched)));
        assert!(events.iter().all(|event| !event.paths.contains(&second)));

        watcher.watcher.unwatch(&first).expect("unwatch first");
        assert_eq!(stream_thread(&watcher), stream);
        watcher
            .watcher
            .watch(
                &unwatched,
                WatchMode {
                    target_mode: TargetMode::NoTrack,
                    ..WatchMode::recursive()
                },
            )
            .expect("replace watch mode");
        assert_eq!(watcher.watcher.stream_paths.len(), 1);
        assert!(watcher.watcher.stream_paths.contains(&unwatched));
        watcher.watcher.unwatch(&unwatched).expect("unwatch last");
        assert!(stream_thread(&watcher).is_none());
    }

    #[test]
    fn event_handler_can_add_a_covered_watch() {
        let tmpdir = testdir();
        let trigger = tmpdir.path().join("trigger");
        let sibling = tmpdir.path().join("sibling");
        std::fs::write(&trigger, "before").expect("create trigger");
        std::fs::write(&sibling, "before").expect("create sibling");

        let watcher = Arc::new(Mutex::new(None::<FsEventWatcher>));
        let weak_watcher = Arc::downgrade(&watcher);
        let callback_trigger = trigger.clone();
        let (applied, result) = unbounded();
        let mut fsevents = FsEventWatcher::new(
            move |event: Result<Event>| {
                if event.is_ok_and(|event| event.paths.contains(&callback_trigger))
                    && let Some(watcher) = weak_watcher.upgrade()
                    && let Some(watcher) = watcher.lock().unwrap().as_mut()
                {
                    let _ = applied.send(watcher.watch(&sibling, WatchMode::recursive()));
                }
            },
            Config::default(),
        )
        .expect("create watcher");
        fsevents
            .watch(&trigger, WatchMode::recursive())
            .expect("watch trigger");
        *watcher.lock().unwrap() = Some(fsevents);

        std::fs::write(trigger, "after").expect("trigger callback");
        result
            .recv_timeout(Duration::from_secs(5))
            .expect("handler completed watch registration")
            .expect("watch sibling");
        let fsevents = watcher.lock().unwrap().take();
        drop(fsevents);
    }

    #[expect(clippy::print_stdout)]
    #[test]
    fn test_fsevent_watcher_drop() {
        use super::*;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();

        {
            let mut watcher = FsEventWatcher::new(tx, Config::default()).unwrap();
            watcher.watch(dir.path(), WatchMode::recursive()).unwrap();
            thread::sleep(Duration::from_millis(2000));
            println!("is running -> {}", watcher.is_running());

            thread::sleep(Duration::from_millis(1000));
            watcher.unwatch(dir.path()).unwrap();
            println!("is running -> {}", watcher.is_running());
        }

        thread::sleep(Duration::from_millis(1000));

        for res in rx {
            let e = res.unwrap();
            println!("debug => {:?} {:?}", e.kind, e.paths);
        }

        println!("in test: {} works", file!());
    }

    #[test]
    fn test_fsevent_watcher_send_and_sync() {
        fn check_send<T: Send + Sync>() {}
        check_send::<FsEventWatcher>();
    }

    fn context_watching_tmp(event_handler: Arc<Mutex<dyn EventHandler>>) -> StreamContextInfo {
        let root = PathBuf::from("/tmp");
        StreamContextInfo {
            event_handler,
            watches: RefCell::new(HashMap::from_iter([(
                root.clone(),
                Watch {
                    recursive: true,
                    stream_path: root,
                },
            )])),
            updates: unbounded().1,
            ignore_filter: IgnoreFilter::default(),
        }
    }

    #[test]
    fn callback_impl_handles_non_utf8_paths_without_panicking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::ptr;

        let (tx, rx) = std::sync::mpsc::channel::<crate::Result<Event>>();
        let event_handler: Arc<Mutex<dyn EventHandler>> = Arc::new(Mutex::new(tx));

        let context = Box::new(context_watching_tmp(event_handler));
        let context_ptr = Box::into_raw(context) as *mut libc::c_void;

        let bytes = b"/tmp/\xff";
        let c_path = CString::new(bytes.as_slice()).expect("cstring");
        let path_ptrs = [c_path.as_ptr()];
        let event_paths = NonNull::new(path_ptrs.as_ptr() as *mut libc::c_void).unwrap();

        let flags_arr = [StreamFlags::ITEM_CREATED.bits() as fs::FSEventStreamEventFlags];
        let event_flags =
            NonNull::new(flags_arr.as_ptr() as *mut fs::FSEventStreamEventFlags).unwrap();

        let ids_arr = [0 as fs::FSEventStreamEventId];
        let event_ids = NonNull::new(ids_arr.as_ptr() as *mut fs::FSEventStreamEventId).unwrap();

        let res = std::panic::catch_unwind(|| unsafe {
            callback_impl(
                ptr::null(),
                context_ptr,
                1,
                event_paths,
                event_flags,
                event_ids,
            );
        });
        unsafe {
            drop(Box::from_raw(context_ptr as *mut StreamContextInfo));
        }

        assert!(res.is_ok(), "callback_impl should not panic");

        let event = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("expected event")
            .expect("expected Ok(Event)");
        assert!(
            event.kind.is_create(),
            "expected create event, got {event:?}"
        );
        assert_eq!(event.paths.len(), 1);
        assert_eq!(event.paths[0].as_os_str().as_bytes(), bytes);
    }

    #[test]
    fn callback_impl_ignores_unknown_flag_bits_without_panicking() {
        use std::ffi::CString;
        use std::ptr;

        let (tx, rx) = std::sync::mpsc::channel::<crate::Result<Event>>();
        let event_handler: Arc<Mutex<dyn EventHandler>> = Arc::new(Mutex::new(tx));

        let context = Box::new(context_watching_tmp(event_handler));
        let context_ptr = Box::into_raw(context) as *mut libc::c_void;

        let c_path = CString::new("/tmp/file").expect("cstring");
        let path_ptrs = [c_path.as_ptr()];
        let event_paths = NonNull::new(path_ptrs.as_ptr() as *mut libc::c_void).unwrap();

        // Include an unknown bit so the old `from_bits(...).unwrap_or_else(panic!)` behavior
        // would have panicked. New behavior should tolerate it.
        let unknown_mask = !StreamFlags::all().bits();
        let unknown_bit = unknown_mask & unknown_mask.wrapping_neg();
        assert_ne!(unknown_bit, 0, "StreamFlags unexpectedly uses all bits");
        let raw_flag = StreamFlags::ITEM_CREATED.bits() | unknown_bit;
        assert!(
            StreamFlags::from_bits(raw_flag).is_none(),
            "raw_flag must include an unknown bit for this test to be meaningful"
        );

        let flags_arr = [raw_flag as fs::FSEventStreamEventFlags];
        let event_flags =
            NonNull::new(flags_arr.as_ptr() as *mut fs::FSEventStreamEventFlags).unwrap();

        let ids_arr = [0 as fs::FSEventStreamEventId];
        let event_ids = NonNull::new(ids_arr.as_ptr() as *mut fs::FSEventStreamEventId).unwrap();

        let res = std::panic::catch_unwind(|| unsafe {
            callback_impl(
                ptr::null(),
                context_ptr,
                1,
                event_paths,
                event_flags,
                event_ids,
            );
        });
        unsafe {
            drop(Box::from_raw(context_ptr as *mut StreamContextInfo));
        }

        assert!(res.is_ok(), "callback_impl should not panic");

        let event = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("expected event")
            .expect("expected Ok(Event)");
        assert!(
            event.kind.is_create(),
            "expected create event, got {event:?}"
        );
    }

    #[test]
    fn translate_flags_ignores_is_file_only_events() {
        assert!(translate_flags(&StreamFlags::IS_FILE, true, false).is_empty());
        assert!(
            translate_flags(
                &(StreamFlags::IS_FILE | StreamFlags::ITEM_CLONED),
                true,
                false
            )
            .is_empty(),
            "type-only clone flags should not produce events"
        );
    }

    #[test]
    fn translate_flags_sets_clone_info_for_file_events() {
        let create = translate_flags(
            &(StreamFlags::ITEM_CREATED | StreamFlags::IS_FILE | StreamFlags::ITEM_CLONED),
            true,
            false,
        );
        assert_eq!(create.len(), 1);
        assert_eq!(create[0].kind, EventKind::Create(CreateKind::File));
        assert_eq!(create[0].info(), Some("is: clone"));

        let modify = translate_flags(
            &(StreamFlags::INODE_META_MOD
                | StreamFlags::ITEM_MODIFIED
                | StreamFlags::IS_FILE
                | StreamFlags::ITEM_CLONED),
            true,
            false,
        );
        assert_eq!(modify.len(), 2);
        assert!(
            modify
                .iter()
                .any(|e| matches!(e.kind, EventKind::Modify(ModifyKind::Metadata(_))))
        );
        assert!(
            modify
                .iter()
                .any(|e| matches!(e.kind, EventKind::Modify(ModifyKind::Data(_))))
        );
        assert!(
            modify.iter().all(|e| e.info() == Some("is: clone")),
            "all events should be annotated as clone-related: {modify:?}"
        );
    }

    #[test]
    fn translate_flags_does_not_override_existing_info() {
        let evs = translate_flags(
            &(StreamFlags::ROOT_CHANGED
                | StreamFlags::ITEM_REMOVED
                | StreamFlags::IS_FILE
                | StreamFlags::ITEM_CLONED),
            true,
            false,
        );
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].info(), Some("root changed"));
    }

    #[test]
    fn does_not_crash_with_empty_path() {
        let mut watcher = FsEventWatcher::new(|_| {}, Config::default()).unwrap();

        let watch_result = watcher.watch(Path::new(""), WatchMode::recursive());
        assert!(
            matches!(
                watch_result,
                Err(Error {
                    kind: ErrorKind::PathNotFound,
                    paths: _
                })
            ),
            "actual: {watch_result:#?}"
        );

        let unwatch_result = watcher.unwatch(Path::new(""));
        assert!(
            matches!(
                unwatch_result,
                Err(Error {
                    kind: ErrorKind::WatchNotFound,
                    paths: _
                })
            ),
            "actual: {unwatch_result:#?}"
        );
    }

    #[test]
    fn create_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        rx.wait_unordered([expected(path).create_file()]);
    }

    #[test]
    fn create_self_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");

        watcher.watch_nonrecursively(&path);

        std::fs::File::create_new(&path).expect("create");

        rx.wait_ordered_exact([expected(&path).create_file()]);
    }

    #[test]
    fn write_file() {
        let tmpdir = testdir();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        let (mut watcher, rx) = watcher();

        watcher.watch_recursively(&tmpdir);

        std::fs::write(&path, b"123").expect("write");

        rx.wait_unordered([expected(&path).modify_data_content()]);
    }

    #[test]
    fn chmod_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        let file = std::fs::File::create_new(&path).expect("create");
        let mut permissions = file.metadata().expect("metadata").permissions();
        permissions.set_readonly(true);

        watcher.watch_recursively(&tmpdir);
        file.set_permissions(permissions).expect("set_permissions");

        rx.wait_unordered([expected(&path).modify_meta_owner()]);
    }

    #[test]
    fn rename_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path = tmpdir.path().join("renamed");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_unordered([expected(path).rename_any(), expected(new_path).rename_any()]);
    }

    #[test]
    fn rename_self_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_nonrecursively(&path);
        let new_path = tmpdir.path().join("renamed");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_unordered([expected(&path).rename_any()]);

        std::fs::rename(&new_path, &path).expect("rename2");

        rx.wait_unordered([expected(&path).rename_any()]);
    }

    #[test]
    fn rename_self_file_no_track() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch(
            &path,
            WatchMode {
                recursive_mode: RecursiveMode::NonRecursive,
                target_mode: TargetMode::NoTrack,
            },
        );

        let new_path = tmpdir.path().join("renamed");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_unordered([expected(&path).rename_any()]);

        let result = watcher.watcher.watch(
            &path,
            WatchMode {
                recursive_mode: RecursiveMode::NonRecursive,
                target_mode: TargetMode::NoTrack,
            },
        );
        assert!(matches!(
            result,
            Err(Error {
                paths: _,
                kind: ErrorKind::PathNotFound
            })
        ));
    }

    #[test]
    fn delete_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::remove_file(&file).expect("remove");

        rx.wait_unordered([expected(&file).remove_file()]);
    }

    #[test]
    fn delete_self_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch_nonrecursively(&file);

        std::fs::remove_file(&file).expect("remove");

        rx.wait_unordered([expected(&file).remove_file()]);

        std::fs::write(&file, "").expect("write");

        rx.wait_ordered_exact([expected(&file).create_file()]);
    }

    #[test]
    fn delete_self_file_no_track() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch(
            &file,
            WatchMode {
                recursive_mode: RecursiveMode::NonRecursive,
                target_mode: TargetMode::NoTrack,
            },
        );

        std::fs::remove_file(&file).expect("remove");

        rx.wait_unordered([expected(&file).remove_file()]);

        std::fs::write(&file, "").expect("write");

        // rx.ensure_empty_with_wait(); // TODO: should unwatch
    }

    #[test]
    fn create_write_overwrite() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let overwritten_file = tmpdir.path().join("overwritten_file");
        let overwriting_file = tmpdir.path().join("overwriting_file");
        std::fs::write(&overwritten_file, "123").expect("write1");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::File::create(&overwriting_file).expect("create");
        std::fs::write(&overwriting_file, "321").expect("write2");
        std::fs::rename(&overwriting_file, &overwritten_file).expect("rename");

        rx.wait_unordered([
            expected(&overwriting_file).create(),
            expected(&overwriting_file).modify_data_content().multiple(),
            expected(&overwriting_file).rename_any(),
            expected(&overwritten_file).rename_any(),
        ]);
    }

    fn assert_track_path_continues_after_recreating_file_in_nested_directory(
        upgrade_from_no_track: bool,
    ) {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let nested_dir = tmpdir.path().join("nested");
        let watched_file = nested_dir.join("watched");
        let moved_file = tmpdir.path().join("moved");
        std::fs::create_dir(&nested_dir).expect("create nested dir");
        std::fs::write(&watched_file, "initial").expect("write watched file");

        watcher.watch_nonrecursively(&tmpdir);
        if upgrade_from_no_track {
            watcher.watch(
                &watched_file,
                WatchMode {
                    recursive_mode: RecursiveMode::NonRecursive,
                    target_mode: TargetMode::NoTrack,
                },
            );
        }
        watcher.watch_nonrecursively(&watched_file);

        std::fs::rename(&watched_file, &moved_file).expect("move watched file");
        std::fs::copy(&moved_file, &watched_file).expect("recreate watched file");
        std::fs::remove_file(&moved_file).expect("remove moved file");

        // Wait until the replacement events are drained before checking the next write.
        for _ in rx.iter() {}

        std::fs::write(&watched_file, "updated").expect("update watched file");
        let received_change = rx.iter().any(|event| {
            event.paths.iter().any(|path| path == &watched_file)
                && matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Data(_))
                )
        });

        assert!(
            received_change,
            "expected a change event after recreating the watched file"
        );
    }

    #[test]
    fn track_path_continues_after_recreating_file_in_nested_directory() {
        assert_track_path_continues_after_recreating_file_in_nested_directory(false);
    }

    #[test]
    fn track_path_upgrade_continues_after_recreating_file_in_nested_directory() {
        assert_track_path_continues_after_recreating_file_in_nested_directory(true);
    }

    #[test]
    fn create_dir() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create");

        rx.wait_unordered([expected(&path).create_folder()]);
    }

    #[test]
    fn chmod_dir() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(true);

        watcher.watch_recursively(&tmpdir);
        std::fs::set_permissions(&path, permissions).expect("set_permissions");

        rx.wait_unordered([expected(&path).modify_meta_owner()]);
    }

    #[test]
    fn rename_dir() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_ordered([
            expected(&path).rename_any(),
            expected(&new_path).rename_any(),
        ]);
    }

    #[test]
    fn delete_dir() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::remove_dir(&path).expect("remove");

        rx.wait_unordered([expected(path).remove_folder()]);
    }

    #[test]
    fn delete_self_dir() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::remove_dir(&path).expect("remove");

        rx.wait_unordered([expected(&path).remove_folder()]);

        std::fs::create_dir(&path).expect("create_dir2");

        rx.wait_ordered([expected(&path).create_folder()]);
    }

    #[test]
    fn delete_self_dir_no_track() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");

        watcher
            .watcher
            .watch(
                &path,
                WatchMode {
                    recursive_mode: RecursiveMode::Recursive,
                    target_mode: TargetMode::NoTrack,
                },
            )
            .expect("watch");
        std::fs::remove_dir(&path).expect("remove");

        rx.wait_unordered([expected(&path).remove_folder()]);

        std::fs::create_dir(&path).expect("create_dir2");

        // rx.ensure_empty_with_wait(); // TODO: should unwatch
    }

    #[test]
    fn delete_parent_of_watched_dir() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let parent = tmpdir.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).expect("create_dir_all");

        watcher.watch_recursively(&child);

        std::fs::remove_dir_all(&parent).expect("remove_dir_all");

        rx.wait_unordered([expected(&child).remove_any()]);
    }

    #[test]
    fn rename_parent_of_watched_dir() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let parent = tmpdir.path().join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).expect("create_dir_all");

        watcher.watch_recursively(&child);

        let new_parent = tmpdir.path().join("renamed_parent");
        std::fs::rename(&parent, &new_parent).expect("rename");

        rx.wait_unordered([expected(&child).remove_any()]);
    }

    #[test]
    fn rename_parent_of_watched_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let parent = tmpdir.path().join("parent");
        let child = parent.join("file");
        std::fs::create_dir(&parent).expect("create dir");
        std::fs::write(&child, "before").expect("create file");
        watcher.watch_recursively(&child);
        assert!(watcher.watcher.stream_paths.contains(&parent));

        std::fs::rename(&parent, tmpdir.path().join("renamed")).expect("rename parent");
        rx.wait_unordered([expected(&child).remove_any()]);
    }

    #[test]
    fn rename_dir_twice() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        let new_path2 = tmpdir.path().join("new_path2");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::rename(&path, &new_path).expect("rename");
        std::fs::rename(&new_path, &new_path2).expect("rename2");

        rx.wait_unordered([
            expected(&path).rename_any(),
            expected(&new_path).rename_any(),
            expected(&new_path2).rename_any(),
        ]);
    }

    #[test]
    fn move_out_of_watched_dir() {
        let tmpdir = testdir();
        let subdir = tmpdir.path().join("subdir");
        let (mut watcher, rx) = watcher();

        let path = subdir.join("entry");
        std::fs::create_dir_all(&subdir).expect("create_dir_all");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&subdir);
        let new_path = tmpdir.path().join("entry");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_unordered([expected(path).rename_any()]);
    }

    #[test]
    #[ignore = "https://github.com/notify-rs/notify/issues/729"]
    fn create_write_write_rename_write_remove() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let file1 = tmpdir.path().join("entry");
        let file2 = tmpdir.path().join("entry2");
        std::fs::File::create_new(&file2).expect("create file2");
        let new_path = tmpdir.path().join("renamed");

        watcher.watch_recursively(&tmpdir);
        std::fs::write(&file1, "123").expect("write 1");
        std::fs::write(&file2, "321").expect("write 2");
        std::fs::rename(&file1, &new_path).expect("rename");
        std::fs::write(&new_path, b"1").expect("write 3");
        std::fs::remove_file(&new_path).expect("remove");

        rx.wait_ordered([
            expected(&file1).create_file(),
            expected(&file1).modify_data_content(),
            expected(&file2).modify_data_content(),
            expected(&file1).rename_any(),
            expected(&new_path).rename_any(),
            expected(&new_path).modify_data_content(),
            expected(&new_path).remove_file(),
        ]);
    }

    #[test]
    fn rename_twice() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path1 = tmpdir.path().join("renamed1");
        let new_path2 = tmpdir.path().join("renamed2");

        std::fs::rename(&path, &new_path1).expect("rename1");
        std::fs::rename(&new_path1, &new_path2).expect("rename2");

        rx.wait_unordered([
            expected(&path).rename_any(),
            expected(&new_path1).rename_any(),
            expected(&new_path2).rename_any(),
        ]);
    }

    #[test]
    fn set_file_mtime() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        let file = std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);

        file.set_modified(
            std::time::SystemTime::now()
                .checked_sub(Duration::from_secs(60 * 60))
                .expect("time"),
        )
        .expect("set_time");

        rx.wait_unordered([expected(&path).modify_meta_any()]);
    }

    #[test]
    fn write_file_non_recursive_watch() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_nonrecursively(&path);

        std::fs::write(&path, b"123").expect("write");

        rx.wait_unordered([expected(path).modify_data_content()]);
    }

    #[test]
    fn write_to_a_hardlink_pointed_to_the_watched_file_triggers_an_event() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let subdir = tmpdir.path().join("subdir");
        let subdir2 = tmpdir.path().join("subdir2");
        let file = subdir.join("file");
        let hardlink = subdir2.join("hardlink");

        std::fs::create_dir(&subdir).expect("create");
        std::fs::create_dir(&subdir2).expect("create2");
        std::fs::write(&file, "").expect("file");
        std::fs::hard_link(&file, &hardlink).expect("hardlink");

        watcher.watch_nonrecursively(&file);

        std::fs::write(&hardlink, "123123").expect("write to the hard link");

        rx.wait_unordered([expected(file).modify_data_content()]);
    }

    #[test]
    fn recursive_creation() {
        let tmpdir = testdir();
        let nested1 = tmpdir.path().join("1");
        let nested2 = tmpdir.path().join("1/2");
        let nested3 = tmpdir.path().join("1/2/3");
        let nested4 = tmpdir.path().join("1/2/3/4");
        let nested5 = tmpdir.path().join("1/2/3/4/5");
        let nested6 = tmpdir.path().join("1/2/3/4/5/6");
        let nested7 = tmpdir.path().join("1/2/3/4/5/6/7");
        let nested8 = tmpdir.path().join("1/2/3/4/5/6/7/8");
        let nested9 = tmpdir.path().join("1/2/3/4/5/6/7/8/9");

        let (mut watcher, rx) = watcher();

        watcher.watch_recursively(&tmpdir);

        std::fs::create_dir_all(&nested9).expect("create_dir_all");

        rx.wait_ordered([
            expected(&nested1).create_folder(),
            expected(&nested2).create_folder(),
            expected(&nested3).create_folder(),
            expected(&nested4).create_folder(),
            expected(&nested5).create_folder(),
            expected(&nested6).create_folder(),
            expected(&nested7).create_folder(),
            expected(&nested8).create_folder(),
            expected(&nested9).create_folder(),
        ]);
    }

    #[test]
    fn upgrade_to_recursive() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("upgrade");
        let deep = tmpdir.path().join("upgrade/deep");
        let file = tmpdir.path().join("upgrade/deep/file");
        std::fs::create_dir_all(&deep).expect("create_dir");

        watcher.watch_nonrecursively(&path);
        std::fs::File::create_new(&file).expect("create");
        std::fs::remove_file(&file).expect("delete");

        rx.wait_ordered([expected(&deep).modify_data_any().optional()]);

        watcher.watch_recursively(&path);
        std::fs::File::create_new(&file).expect("create");

        rx.wait_ordered([expected(&file).create_file()]);
    }

    // Replaces a test that watched 4097 paths to provoke an `FSEventStreamStart` failure
    // (https://github.com/fsnotify/fsevents/issues/48). That path count is exactly what
    // closes fd 0, so the test corrupted the process it ran in.
    #[test]
    fn refuses_more_paths_than_fsevents_can_carry() {
        let budget = fsevents_path_budget().expect("path budget");
        if budget > 4096 {
            eprintln!("skipping: RLIMIT_NOFILE leaves a budget of {budget} paths");
            return;
        }

        let tmpdir = testdir();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut watcher = FsEventWatcher::new(tx, Config::default().with_max_fsevent_paths(0))
            .expect("create watcher");

        let mut paths = watcher.paths_mut();
        let depth = (usize::BITS - budget.leading_zeros()).max(1);
        for i in 0..=budget {
            // Use a binary tree so the fork's sibling-path consolidation does not
            // merge the paths before the FSEvents safety check sees them.
            let mut path = tmpdir.path().to_path_buf();
            for bit in (0..depth).rev() {
                path.push(if i & (1 << bit) == 0 { "0" } else { "1" });
            }
            std::fs::create_dir_all(&path).expect("create_dir");
            paths.add(&path, WatchMode::non_recursive()).expect("add");
        }
        let err = paths
            .commit()
            .expect_err("watching more paths than the budget must fail");
        assert!(
            matches!(err.kind, ErrorKind::MaxFilesWatch),
            "expected MaxFilesWatch, got {err:?}"
        );
    }

    #[test]
    fn path_budget_is_shared_across_live_streams() {
        static ACTIVE_PATHS: AtomicUsize = AtomicUsize::new(0);

        let first = FseventsPathReservation::acquire(&ACTIVE_PATHS, 15, 21)
            .expect("first stream must fit within the budget");
        let active_path_count = FseventsPathReservation::acquire(&ACTIVE_PATHS, 15, 21)
            .expect_err("the combined path count must exceed the budget");
        assert_eq!(active_path_count, 15);

        drop(first);

        let second = FseventsPathReservation::acquire(&ACTIVE_PATHS, 15, 21)
            .expect("stopping the first stream must release its paths");
        drop(second);
        assert_eq!(ACTIVE_PATHS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn rename_then_remove_remove_event_must_be_the_last_one() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path1 = tmpdir.path().join("renamed1");
        let new_path2 = tmpdir.path().join("renamed2");

        std::fs::rename(&path, &new_path1).expect("rename1");
        std::fs::rename(&new_path1, &new_path2).expect("rename2");

        std::fs::remove_file(&new_path2).expect("remove_file");

        loop {
            let ev = rx.recv();
            if matches!(ev.kind, EventKind::Remove(RemoveKind::File)) {
                assert_eq!(&ev.paths, &[new_path2]);
                break;
            }
        }

        rx.ensure_empty();
    }
}
