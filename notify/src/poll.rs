//! Generic Watcher implementation based on polling
//!
//! Checks the `watch`ed paths periodically to detect changes. This implementation only uses
//! Rust stdlib APIs and should work on all of the platforms it supports.

use crate::{
    Config, Error, EventHandler, IgnoreFilter, PathsMut, Receiver, Result, Sender, WatchMode,
    Watcher, poll::data::WatchData, unbounded,
};
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// Event sent for registered handlers on initial directory scans
pub type ScanEvent = crate::Result<PathBuf>;

/// Handler trait for receivers of [`ScanEvent`].
/// Very much the same as [`EventHandler`], but including the Result.
///
/// See the full example for more information.
pub trait ScanEventHandler: Send + 'static {
    /// Handles an event.
    fn handle_event(&mut self, event: ScanEvent);
}

impl<F> ScanEventHandler for F
where
    F: FnMut(ScanEvent) + Send + 'static,
{
    fn handle_event(&mut self, event: ScanEvent) {
        (self)(event);
    }
}

#[cfg(feature = "crossbeam-channel")]
impl ScanEventHandler for crossbeam_channel::Sender<ScanEvent> {
    fn handle_event(&mut self, event: ScanEvent) {
        let result = self.send(event);
        if let Err(e) = result {
            tracing::error!(?e, "failed to send scan event result");
        }
    }
}

#[cfg(feature = "flume")]
impl ScanEventHandler for flume::Sender<ScanEvent> {
    fn handle_event(&mut self, event: ScanEvent) {
        let result = self.send(event);
        if let Err(e) = result {
            tracing::error!(?e, "failed to send scan event result");
        }
    }
}

impl ScanEventHandler for std::sync::mpsc::Sender<ScanEvent> {
    fn handle_event(&mut self, event: ScanEvent) {
        let result = self.send(event);
        if let Err(e) = result {
            tracing::error!(?e, "failed to send scan event result");
        }
    }
}

impl ScanEventHandler for () {
    fn handle_event(&mut self, _event: ScanEvent) {}
}

use data::DataBuilder;
mod data {
    use crate::{
        Error, EventHandler, IgnoreFilter, Result, WatchMode,
        consolidating_path_trie::WatchPathTrie,
        event::{CreateKind, DataChange, Event, EventKind, MetadataKind, ModifyKind, RemoveKind},
    };
    use rustc_hash::FxBuildHasher;
    use std::{
        cell::RefCell,
        collections::{BTreeMap, HashMap, HashSet, hash_map::RandomState},
        fmt::{self, Debug},
        fs::{File, FileType, Metadata},
        hash::{BuildHasher, Hasher},
        io::{self, Read},
        ops::Bound::{Included, Unbounded},
        path::{Path, PathBuf},
        time::{Instant, SystemTime},
    };
    use walkdir::WalkDir;

    use super::ScanEventHandler;

    /// Builder for [`WatchData`] & [`PathData`].
    pub(super) struct DataBuilder {
        emitter: EventEmitter,
        scan_emitter: Option<Box<RefCell<dyn ScanEventHandler>>>,

        // TODO: May allow user setup their custom BuildHasher / BuildHasherDefault
        // in future.
        build_hasher: Option<RandomState>,

        // current timestamp for building Data.
        now: Instant,
    }

    impl DataBuilder {
        pub(super) fn new<F, G>(
            event_handler: F,
            compare_content: bool,
            scan_emitter: Option<G>,
        ) -> Self
        where
            F: EventHandler,
            G: ScanEventHandler,
        {
            let scan_emitter = match scan_emitter {
                None => None,
                Some(v) => {
                    // workaround for a weird type resolution bug when directly going to dyn Trait
                    let intermediate: Box<RefCell<dyn ScanEventHandler>> =
                        Box::new(RefCell::new(v));
                    Some(intermediate)
                }
            };
            Self {
                emitter: EventEmitter::new(event_handler),
                scan_emitter,
                build_hasher: compare_content.then(RandomState::default),
                now: Instant::now(),
            }
        }

        /// Update internal timestamp.
        pub(super) fn update_timestamp(&mut self) {
            self.now = Instant::now();
        }

        /// Create [`PathData`].
        fn build_path_data(&self, meta_path: &MetaPath) -> PathData {
            PathData::new(self, meta_path)
        }

        fn emit_initial_scan(&self, path: PathBuf) {
            if let Some(ref emitter) = self.scan_emitter {
                emitter.borrow_mut().handle_event(Ok(path));
            }
        }
    }

    impl Debug for DataBuilder {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.debug_struct("DataBuilder")
                .field("build_hasher", &self.build_hasher)
                .field("now", &self.now)
                .finish_non_exhaustive()
        }
    }

    type SingleWatchHandlerMap = HashMap<PathBuf, /* recursive */ bool, FxBuildHasher>;

    #[derive(Debug)]
    struct WatchHandlers {
        recursive_paths: WatchPathTrie,
        non_recursive_paths: HashSet<PathBuf, FxBuildHasher>,
        current: SingleWatchHandlerMap,
        next: SingleWatchHandlerMap,
        is_stale: bool,
    }

    impl WatchHandlers {
        fn new() -> Self {
            Self {
                recursive_paths: WatchPathTrie::new(false),
                non_recursive_paths: HashSet::default(),
                current: HashMap::default(),
                next: HashMap::default(),
                is_stale: false,
            }
        }

        fn add_path(&mut self, path: &Path, recursive: bool) {
            if recursive {
                self.recursive_paths.add(path);
            } else {
                self.non_recursive_paths.insert(path.to_owned());
            }
        }

        fn remove_path(&mut self, path: &Path, recursive: bool) {
            if recursive {
                self.recursive_paths.remove(path);
            } else {
                self.non_recursive_paths.remove(path);
            }
        }

        fn recalculate(&mut self) {
            self.next.clear();
            self.is_stale = true;
            self.next.extend(
                self.non_recursive_paths
                    .iter()
                    .cloned()
                    .map(|path| (path, false)),
            );
            self.next.extend(
                self.recursive_paths
                    .roots(0)
                    .into_iter()
                    .map(|path| (path, true)),
            );
        }

        fn use_handlers(&mut self) -> (&SingleWatchHandlerMap, Option<SingleWatchHandlerMap>) {
            if self.is_stale {
                let old_next = std::mem::take(&mut self.next);
                let old_current = std::mem::replace(&mut self.current, old_next);
                self.is_stale = false;
                return (&self.current, Some(old_current));
            }
            (&self.current, None)
        }
    }

    #[derive(Debug)]
    pub(super) struct WatchData {
        // config part, won't change.
        follow_symlinks: bool,
        ignore_filter: IgnoreFilter,

        // current status part.
        watches: BTreeMap<PathBuf, WatchMode>,
        watch_handlers: WatchHandlers,
        all_path_data: HashMap<PathBuf, PathData, FxBuildHasher>,
    }

    impl WatchData {
        /// Create a new `WatchData`.
        pub fn new(follow_symlinks: bool, ignore_filter: IgnoreFilter) -> Self {
            Self {
                follow_symlinks,
                ignore_filter,
                watches: BTreeMap::new(),
                watch_handlers: WatchHandlers::new(),
                all_path_data: HashMap::default(),
            }
        }

        /// Returns whether registration needs a full rescan to establish its baseline.
        pub fn add_watch(
            &mut self,
            path: PathBuf,
            mode: WatchMode,
            data_builder: &DataBuilder,
        ) -> Result<bool> {
            // an ignored path is not watched
            if self.ignore_filter.is_path_ignored(&path) {
                return Ok(false);
            }
            if mode.target_mode == crate::TargetMode::NoTrack && !path.exists() {
                return Err(crate::Error::path_not_found().add_path(path));
            }

            if !self.watch_handlers.is_stale
                && path.is_absolute()
                && !self.overlaps_watch(&path)
                && let Ok(metadata) = path.symlink_metadata()
                && (metadata.is_file() || metadata.is_dir())
            {
                let recursive = mode.recursive_mode.is_recursive();
                let root = if recursive {
                    path.components().collect()
                } else {
                    path.clone()
                };
                self.insert_watch(path, mode);
                self.watch_handlers.current.insert(root.clone(), recursive);
                if metadata.is_dir() {
                    for (path, data) in Self::scan_path_data(
                        data_builder,
                        std::iter::once((root.as_path(), recursive)),
                        self.follow_symlinks,
                        &self.ignore_filter,
                    ) {
                        self.all_path_data.insert(path.clone(), data);
                        data_builder.emit_initial_scan(path);
                    }
                } else {
                    let meta_path = MetaPath::from_parts_unchecked(root, metadata);
                    let data = data_builder.build_path_data(&meta_path);
                    let root = meta_path.into_path();
                    self.all_path_data.insert(root.clone(), data);
                    data_builder.emit_initial_scan(root);
                }
                return Ok(false);
            }

            self.insert_watch(path, mode);
            self.watch_handlers.recalculate();
            Ok(true)
        }

        fn insert_watch(&mut self, path: PathBuf, mode: WatchMode) {
            let recursive = mode.recursive_mode.is_recursive();
            let previous = self
                .watches
                .get(&path)
                .map(|mode| mode.recursive_mode.is_recursive());
            if previous != Some(recursive) {
                if let Some(previous) = previous {
                    self.watch_handlers.remove_path(&path, previous);
                }
                self.watch_handlers.add_path(&path, recursive);
            }
            self.watches.insert(path, mode);
        }

        fn overlaps_watch(&self, path: &Path) -> bool {
            // A path sorts just before its descendants, so one range entry suffices.
            path.ancestors()
                .skip(1)
                .any(|ancestor| self.watches.contains_key(ancestor))
                || self
                    .watches
                    .range::<Path, _>((Included(path), Unbounded))
                    .next()
                    .is_some_and(|(candidate, _)| candidate.starts_with(path))
        }

        pub fn add_watch_multiple(&mut self, paths: Vec<(PathBuf, WatchMode)>) -> Result<()> {
            for (path, mode) in paths {
                // an ignored path is not watched
                if self.ignore_filter.is_path_ignored(&path) {
                    continue;
                }
                if mode.target_mode == crate::TargetMode::NoTrack && !path.exists() {
                    return Err(crate::Error::path_not_found().add_path(path));
                }

                self.insert_watch(path, mode);
            }
            self.watch_handlers.recalculate();
            Ok(())
        }

        pub fn remove_watch(&mut self, path: &Path) -> Result<()> {
            let Some(mode) = self.watches.remove(path) else {
                // an ignored path is never watched, so unwatching it is not an error
                return if self.ignore_filter.is_path_ignored(path) {
                    Ok(())
                } else {
                    Err(Error::watch_not_found())
                };
            };
            self.watch_handlers
                .remove_path(path, mode.recursive_mode.is_recursive());
            self.watch_handlers.recalculate();
            Ok(())
        }

        /// Rescan filesystem and update this `WatchData`.
        ///
        /// # Side effect
        ///
        /// This function may emit event by `data_builder.emitter`.
        pub(super) fn rescan(&mut self, data_builder: &DataBuilder) {
            let (watch_handlers, old_watch_handlers) = self.watch_handlers.use_handlers();

            // scan current filesystem.
            tracing::trace!("rescanning");
            for (path, new_path_data) in Self::scan_path_data(
                data_builder,
                watch_handlers
                    .iter()
                    .map(|(path, &recursive)| (path.as_path(), recursive)),
                self.follow_symlinks,
                &self.ignore_filter,
            ) {
                let event_kind = if let Some(old_path_data) = self.all_path_data.get_mut(&path) {
                    let event_kind =
                        PathData::compare_to_kind(Some(&*old_path_data), Some(&new_path_data));
                    *old_path_data = new_path_data;
                    event_kind
                } else {
                    let event_kind = PathData::compare_to_kind(None, Some(&new_path_data));
                    self.all_path_data.insert(path.clone(), new_path_data);
                    event_kind
                };

                let is_initial = old_watch_handlers
                    .as_ref()
                    .is_some_and(|old_watch_handlers| {
                        !old_watch_handlers.contains_key(&path)
                            && !path.ancestors().skip(1).any(|ancestor| {
                                old_watch_handlers
                                    .get(ancestor)
                                    .is_some_and(|is_recursive| *is_recursive)
                            })
                    });
                if is_initial {
                    data_builder.emit_initial_scan(path);
                } else if let Some(event_kind) = event_kind {
                    let event = Event::new(event_kind).add_path(path);
                    data_builder.emitter.emit_ok(event);
                }
            }

            // scan for disappeared paths.
            let mut disappeared_paths = Vec::new();
            for (path, path_data) in &self.all_path_data {
                if path_data.last_check < data_builder.now {
                    disappeared_paths.push(path.clone());
                }
            }

            // remove disappeared paths
            for path in disappeared_paths {
                let old_path_data = self.all_path_data.remove(&path);

                if let Some(event_kind) = PathData::compare_to_kind(old_path_data.as_ref(), None) {
                    let event = Event::new(event_kind).add_path(path);
                    data_builder.emitter.emit_ok(event);
                }
            }
        }

        /// Scan the supplied watch roots using the configured traversal rules.
        ///
        /// # Side Effect
        ///
        /// This function may emit some IO Error events by `data_builder.emitter`.
        fn scan_path_data<'a>(
            data_builder: &'a DataBuilder,
            roots: impl Iterator<Item = (&'a Path, bool)>,
            follow_symlinks: bool,
            ignore_filter: &'a IgnoreFilter,
        ) -> impl Iterator<Item = (PathBuf, PathData)> {
            roots.flat_map(move |(path, is_recursive)| {
                tracing::trace!(?path, is_recursive, "scanning watch handler");

                // WalkDir return only one entry if root is a file (not a folder),
                // so we can use single logic to do the both file & dir's jobs.
                //
                // See: https://docs.rs/walkdir/2.0.1/walkdir/struct.WalkDir.html#method.new
                ignore_filter
                    .walk(
                        WalkDir::new(path)
                            .follow_links(follow_symlinks)
                            .max_depth(if is_recursive { usize::MAX } else { 1 }),
                    )
                    .filter_map(|entry_res| match entry_res {
                        Ok(entry) => Some(entry),
                        Err(err) => {
                            tracing::warn!("walkdir error scanning {err:?}");

                            if let Some(io_error) = err.io_error() {
                                if io_error.kind() == io::ErrorKind::NotFound {
                                    return None;
                                }
                                // clone an io::Error, so we have to create a new one.
                                let new_io_error = io::Error::new(io_error.kind(), err.to_string());
                                data_builder.emitter.emit_io_err(new_io_error, err.path());
                            } else {
                                let crate_err =
                                    Error::new(crate::ErrorKind::Generic(err.to_string()));
                                data_builder.emitter.emit(Err(crate_err));
                            }
                            None
                        }
                    })
                    .filter_map(move |entry| match entry.metadata() {
                        Ok(metadata) => {
                            let path = entry.into_path();
                            let meta_path = MetaPath::from_parts_unchecked(path, metadata);
                            let data_path = data_builder.build_path_data(&meta_path);

                            Some((meta_path.into_path(), data_path))
                        }
                        Err(err) => {
                            if let Some(io_error) = err.io_error()
                                && io_error.kind() == io::ErrorKind::NotFound
                            {
                                return None;
                            }

                            // emit event.
                            let path = entry.into_path();
                            data_builder.emitter.emit_io_err(err, Some(path));

                            None
                        }
                    })
            })
        }
    }

    /// Stored data for a one path locations.
    ///
    /// See [`WatchData`] for more detail.
    #[derive(Debug, Clone)]
    struct PathData {
        /// File updated time.
        mtime: SystemTime,

        file_type: FileType,

        /// Content's hash value, only available if user request compare file
        /// contents and read successful.
        hash: Option<u64>,

        /// Checked time.
        last_check: Instant,
    }

    impl PathData {
        /// Create a new `PathData`.
        fn new(data_builder: &DataBuilder, meta_path: &MetaPath) -> PathData {
            let metadata = meta_path.metadata();

            PathData {
                mtime: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                file_type: metadata.file_type(),
                hash: data_builder
                    .build_hasher
                    .as_ref()
                    .filter(|_| metadata.is_file())
                    .and_then(|build_hasher| {
                        Self::get_content_hash(build_hasher, meta_path.path()).ok()
                    }),

                last_check: data_builder.now,
            }
        }

        /// Get hash value for the data content in given file `path`.
        fn get_content_hash(build_hasher: &RandomState, path: &Path) -> io::Result<u64> {
            let mut hasher = build_hasher.build_hasher();
            let mut file = File::open(path)?;
            let mut buf = [0; 512];

            loop {
                let n = match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(len) => len,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };

                hasher.write(&buf[..n]);
            }

            Ok(hasher.finish())
        }

        /// Get `CreateKind` by file type.
        fn get_create_kind(&self) -> CreateKind {
            #[expect(clippy::filetype_is_file)]
            if self.file_type.is_dir() {
                CreateKind::Folder
            } else if self.file_type.is_file() {
                CreateKind::File
            } else {
                CreateKind::Any
            }
        }

        /// Get `RemoveKind` by file type.
        fn get_remove_kind(&self) -> RemoveKind {
            #[expect(clippy::filetype_is_file)]
            if self.file_type.is_dir() {
                RemoveKind::Folder
            } else if self.file_type.is_file() {
                RemoveKind::File
            } else {
                RemoveKind::Any
            }
        }

        /// Get [`EventKind`] by compare two optional [`PathData`].
        fn compare_to_kind(old: Option<&PathData>, new: Option<&PathData>) -> Option<EventKind> {
            match (old, new) {
                (Some(old), Some(new)) => {
                    if new.mtime > old.mtime {
                        Some(EventKind::Modify(ModifyKind::Metadata(
                            MetadataKind::WriteTime,
                        )))
                    } else if new.hash != old.hash {
                        Some(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                    } else {
                        None
                    }
                }
                (None, Some(new)) => Some(EventKind::Create(new.get_create_kind())),
                (Some(old), None) => Some(EventKind::Remove(old.get_remove_kind())),
                (None, None) => None,
            }
        }
    }

    /// Compose path and its metadata.
    ///
    /// This data structure designed for make sure path and its metadata can be
    /// transferred in consistent way, and may avoid some duplicated
    /// `fs::metadata()` function call in some situations.
    #[derive(Debug)]
    pub(super) struct MetaPath {
        path: PathBuf,
        metadata: Metadata,
    }

    impl MetaPath {
        /// Create `MetaPath` by given parts.
        ///
        /// # Invariant
        ///
        /// User must make sure the input `metadata` are associated with `path`.
        fn from_parts_unchecked(path: PathBuf, metadata: Metadata) -> Self {
            Self { path, metadata }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn metadata(&self) -> &Metadata {
            &self.metadata
        }

        fn into_path(self) -> PathBuf {
            self.path
        }
    }

    /// Thin wrapper for outer event handler, for easy to use.
    struct EventEmitter(
        // Use `RefCell` to make sure `emit()` only need shared borrow of self (&self).
        // Use `Box` to make sure EventEmitter is Sized.
        Box<RefCell<dyn EventHandler>>,
    );

    impl EventEmitter {
        fn new<F: EventHandler>(event_handler: F) -> Self {
            Self(Box::new(RefCell::new(event_handler)))
        }

        /// Emit single event.
        fn emit(&self, event: crate::Result<Event>) {
            self.0.borrow_mut().handle_event(event);
        }

        /// Emit event.
        fn emit_ok(&self, event: Event) {
            self.emit(Ok(event));
        }

        /// Emit io error event.
        fn emit_io_err<E, P>(&self, err: E, path: Option<P>)
        where
            E: Into<io::Error>,
            P: Into<PathBuf>,
        {
            let e = crate::Error::io(err.into());
            if let Some(path) = path {
                self.emit(Err(e.add_path(path.into())));
            } else {
                self.emit(Err(e));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn scan_plan_retains_covered_recursive_paths() {
            let dir = crate::test::testdir();
            let root = dir.path().to_path_buf();
            let child = root.join("child");
            std::fs::create_dir(&child).expect("create child directory");
            let mut data = WatchData::new(true, IgnoreFilter::default());
            let builder = DataBuilder::new(|_| {}, false, None::<fn(crate::poll::ScanEvent)>);
            let recursive = WatchMode::recursive();

            assert!(
                !data
                    .add_watch(root.clone(), recursive, &builder)
                    .expect("register independent root")
            );
            data.add_watch_multiple(vec![(child.clone(), recursive), (child.clone(), recursive)])
                .expect("register covered child");
            assert_eq!(
                data.watch_handlers.use_handlers().0,
                &SingleWatchHandlerMap::from_iter([(root.clone(), true)]),
            );

            data.remove_watch(&root).expect("remove covering root");
            assert_eq!(
                data.watch_handlers.use_handlers().0,
                &SingleWatchHandlerMap::from_iter([(child.clone(), true)]),
            );
            data.add_watch(child.clone(), WatchMode::non_recursive(), &builder)
                .expect("replace child mode");
            assert_eq!(
                data.watch_handlers.use_handlers().0,
                &SingleWatchHandlerMap::from_iter([(child, false)]),
            );
        }
    }
}

enum EventLoopMsg {
    AddWatch(PathBuf, WatchMode, Sender<Result<()>>),
    AddWatchMultiple(Vec<(PathBuf, WatchMode)>, Sender<Result<()>>),
    RemoveWatch(PathBuf, Sender<Result<()>>),
    #[cfg(test)]
    WaitNextScan(Sender<Result<()>>),
    /// currently used only for manual polling
    Poll,
    Shutdown,
}

struct PollPathsMut<'a> {
    inner: &'a mut PollWatcher,
    add_paths: Vec<(PathBuf, WatchMode)>,
}
impl<'a> PollPathsMut<'a> {
    fn new(watcher: &'a mut PollWatcher) -> Self {
        Self {
            inner: watcher,
            add_paths: Vec::new(),
        }
    }
}
impl PathsMut for PollPathsMut<'_> {
    #[tracing::instrument(level = "debug", skip(self))]
    fn add(&mut self, path: &Path, watch_mode: WatchMode) -> Result<()> {
        self.add_paths.push((path.to_owned(), watch_mode));
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn remove(&mut self, path: &Path) -> Result<()> {
        self.inner.unwatch_inner(path)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn commit(self: Box<Self>) -> Result<()> {
        let paths = self.add_paths;
        self.inner.watch_multiple_inner(paths)
    }
}

/// Polling based `Watcher` implementation.
///
/// By default scans through all files and checks for changed entries based on their change date.
/// Can also be changed to perform file content change checks.
///
/// See [Config] for more details.
#[derive(Debug)]
pub struct PollWatcher {
    delay: Option<Duration>,
    follow_symlinks: bool,
    ignore_filter: IgnoreFilter,

    event_loop_tx: Sender<EventLoopMsg>,
}

impl PollWatcher {
    /// Create a new [`PollWatcher`], configured as needed.
    #[expect(clippy::needless_pass_by_value, reason = "public API")]
    pub fn new<F: EventHandler>(event_handler: F, config: Config) -> crate::Result<PollWatcher> {
        Ok(Self::with_opt::<_, ()>(event_handler, &config, None))
    }

    /// Actively poll for changes. Can be combined with a timeout of 0 to perform only manual polling.
    pub fn poll(&self) -> crate::Result<()> {
        self.event_loop_tx
            .send(EventLoopMsg::Poll)
            .map_err(|_| Error::generic("failed to send poll message"))?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn wait_next_scan(&self) -> crate::Result<()> {
        let (tx, rx) = unbounded();
        self.event_loop_tx
            .send(EventLoopMsg::WaitNextScan(tx))
            .map_err(|_| Error::generic("failed to send WaitNextScan message"))?;
        rx.recv().unwrap()
    }

    /// Returns a sender to initiate changes detection.
    #[cfg(test)]
    pub(crate) fn poll_sender(&self) -> Sender<()> {
        let inner_tx = self.event_loop_tx.clone();
        let (tx, rx) = unbounded();
        thread::Builder::new()
            .name("notify-rs poll loop".to_string())
            .spawn(move || {
                for () in &rx {
                    if let Err(err) = inner_tx.send(EventLoopMsg::Poll) {
                        tracing::error!(?err, "failed to send poll message");
                    }
                }
            })
            .unwrap();
        tx
    }

    /// Create a new [`PollWatcher`] with an scan event handler.
    ///
    /// `scan_fallback` is called on the initial scan with all files seen by the pollwatcher.
    #[expect(clippy::needless_pass_by_value, reason = "public API")]
    pub fn with_initial_scan<F: EventHandler, G: ScanEventHandler>(
        event_handler: F,
        config: Config,
        scan_callback: G,
    ) -> crate::Result<PollWatcher> {
        Ok(Self::with_opt(event_handler, &config, Some(scan_callback)))
    }

    /// create a new [`PollWatcher`] with all options.
    fn with_opt<F: EventHandler, G: ScanEventHandler>(
        event_handler: F,
        config: &Config,
        scan_callback: Option<G>,
    ) -> PollWatcher {
        let (tx, rx) = unbounded();

        let poll_watcher = PollWatcher {
            delay: config.poll_interval(),
            follow_symlinks: config.follow_symlinks(),
            ignore_filter: config.ignored().clone(),

            event_loop_tx: tx,
        };

        let data_builder =
            DataBuilder::new(event_handler, config.compare_contents(), scan_callback);
        poll_watcher.run(rx, data_builder);

        poll_watcher
    }

    fn run(&self, rx: Receiver<EventLoopMsg>, mut data_builder: DataBuilder) {
        let delay = self.delay;
        let follow_symlinks = self.follow_symlinks;
        let ignore_filter = self.ignore_filter.clone();

        let result = thread::Builder::new()
            .name("notify-rs poll loop".to_string())
            .spawn(move || {
                let mut watch_data = WatchData::new(follow_symlinks, ignore_filter);
                let mut pending_add: Option<(Sender<Result<()>>, Result<()>)> = None;
                let mut scan = true;
                let mut last_scan = Instant::now();

                loop {
                    if scan || delay.is_some_and(|delay| last_scan.elapsed() >= delay) {
                        data_builder.update_timestamp();
                        watch_data.rescan(&data_builder);
                        last_scan = Instant::now();
                    }
                    // Establish the baseline before returning from watch registration.
                    if let Some((tx, result)) = pending_add.take()
                        && let Err(e) = tx.send(result)
                    {
                        tracing::error!(?e, "failed to send watch response");
                    }

                    // TODO: v7.0 use delay - (Instant::now().saturating_duration_since(start))
                    let result = if let Some(delay) = delay {
                        rx.recv_timeout(delay.saturating_sub(last_scan.elapsed()))
                            .or_else(|e| match e {
                                mpsc::RecvTimeoutError::Timeout => Ok(EventLoopMsg::Poll),
                                mpsc::RecvTimeoutError::Disconnected => Err(mpsc::RecvError),
                            })
                    } else {
                        rx.recv()
                    };
                    scan = true;
                    match result {
                        Ok(EventLoopMsg::AddWatch(path, mode, resp_tx)) => {
                            data_builder.update_timestamp();
                            let result = watch_data.add_watch(path, mode, &data_builder);
                            scan = !matches!(result, Ok(false));
                            pending_add = Some((resp_tx, result.map(|_| ())));
                        }
                        Ok(EventLoopMsg::AddWatchMultiple(paths, resp_tx)) => {
                            pending_add = Some((resp_tx, watch_data.add_watch_multiple(paths)));
                        }
                        Ok(EventLoopMsg::RemoveWatch(path, resp_tx)) => {
                            let result = resp_tx.send(watch_data.remove_watch(&path));
                            if let Err(e) = result {
                                tracing::error!(?e, "failed to send RemoveWatch response");
                            }
                        }
                        Ok(EventLoopMsg::Poll) => {
                            // continue the loop
                        }
                        #[cfg(test)]
                        Ok(EventLoopMsg::WaitNextScan(resp_tx)) => {
                            let result = resp_tx.send(Ok(()));
                            if let Err(e) = result {
                                tracing::error!(?e, "failed to send WaitNextScan response");
                            }
                        }
                        Ok(EventLoopMsg::Shutdown) => {
                            break;
                        }
                        Err(e) => {
                            tracing::error!(?e, "failed to receive poll message");
                        }
                    }
                }
            });
        if let Err(e) = result {
            tracing::error!(?e, "failed to start poll watcher thread");
        }
    }

    /// Watch a path location.
    fn watch_inner(&self, path: &Path, watch_mode: WatchMode) -> crate::Result<()> {
        let (tx, rx) = unbounded();
        self.event_loop_tx
            .send(EventLoopMsg::AddWatch(path.to_path_buf(), watch_mode, tx))?;
        rx.recv().unwrap()
    }

    fn watch_multiple_inner(&self, paths: Vec<(PathBuf, WatchMode)>) -> crate::Result<()> {
        let (tx, rx) = unbounded();
        self.event_loop_tx
            .send(EventLoopMsg::AddWatchMultiple(paths, tx))?;
        rx.recv().unwrap()
    }

    /// Unwatch a path.
    ///
    /// Return `Err(_)` if given path has't be monitored.
    fn unwatch_inner(&self, path: &Path) -> crate::Result<()> {
        let (tx, rx) = unbounded();
        self.event_loop_tx
            .send(EventLoopMsg::RemoveWatch(path.to_path_buf(), tx))?;
        rx.recv().unwrap()
    }
}

impl Watcher for PollWatcher {
    /// Create a new [`PollWatcher`].
    #[tracing::instrument(level = "debug", skip(event_handler))]
    fn new<F: EventHandler>(event_handler: F, config: Config) -> crate::Result<Self> {
        Self::new(event_handler, config)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn watch(&mut self, path: &Path, watch_mode: WatchMode) -> crate::Result<()> {
        self.watch_inner(path, watch_mode)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn paths_mut<'me>(&'me mut self) -> Box<dyn PathsMut + 'me> {
        Box::new(PollPathsMut::new(self))
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn unwatch(&mut self, path: &Path) -> crate::Result<()> {
        self.unwatch_inner(path)
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::PollWatcher
    }
}

impl Drop for PollWatcher {
    fn drop(&mut self) {
        let result = self.event_loop_tx.send(EventLoopMsg::Shutdown);
        if let Err(e) = result {
            tracing::error!(?e, "failed to send shutdown message to poll watcher thread");
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_family = "wasm")]
    use std::thread::sleep;
    use std::time::Duration;

    use super::PollWatcher;
    use crate::{
        Error, ErrorKind, RecursiveMode, TargetMode, WatchMode, Watcher, event::EventKind, test::*,
    };

    fn watcher() -> (TestWatcher<PollWatcher>, Receiver) {
        poll_watcher_channel()
    }

    fn ignoring_watcher() -> (TestWatcher<PollWatcher>, Receiver) {
        poll_watcher_channel_with_config(
            ignoring_config()
                .with_compare_contents(true)
                .with_manual_polling(),
        )
    }

    #[test]
    fn ignored_directory_is_not_scanned() {
        let tmpdir = testdir();
        let ignored = tmpdir.path().join("node_modules/pkg/index.js");
        std::fs::create_dir_all(ignored.parent().unwrap()).expect("create dir");
        std::fs::write(&ignored, "").expect("write");

        let (mut watcher, rx) = ignoring_watcher();
        watcher.watch_recursively(&tmpdir);
        // watching an ignored path does nothing
        watcher.watch_recursively(ignored.parent().unwrap());
        watcher.watcher.wait_next_scan().expect("wait next scan");

        std::fs::write(&ignored, "123").expect("write");
        let path = tmpdir.path().join("index.js");
        std::fs::File::create_new(&path).expect("Unable to create");

        rx.sleep_until_parent_contains(&path);
        rx.sleep_until_exists(&path);

        rx.wait_unordered_exact([
            expected(&path).create_file(),
            expected(tmpdir.path()).modify_meta_mtime().optional(),
        ])
        .ensure_no_tail();

        watcher
            .watcher
            .unwatch(ignored.parent().unwrap())
            .expect("unwatch");
        // a path that is neither watched nor ignored is still an error
        watcher
            .watcher
            .unwatch(&tmpdir.path().join("src"))
            .expect_err("unwatch");
    }

    #[test]
    fn poll_watcher_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<PollWatcher>();
    }

    #[test]
    fn watch_registration_waits_for_initial_scan() {
        for multiple in [false, true] {
            let tmpdir = testdir();
            let path = tmpdir.path().to_path_buf();

            let (scan_tx, scan_rx) = std::sync::mpsc::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            let watcher = PollWatcher::with_initial_scan(
                |_| {},
                crate::Config::default().with_manual_polling(),
                move |event: super::ScanEvent| {
                    event.expect("initial scan");
                    scan_tx.send(()).expect("signal initial scan");
                    resume_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("resume initial scan");
                },
            )
            .expect("create watcher");
            let mode = WatchMode::non_recursive();
            let (response_tx, response_rx) = crate::unbounded();
            let request = if multiple {
                super::EventLoopMsg::AddWatchMultiple(vec![(path, mode)], response_tx)
            } else {
                super::EventLoopMsg::AddWatch(path, mode, response_tx)
            };
            watcher.event_loop_tx.send(request).expect("register watch");

            scan_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("initial scan started");
            let response_during_scan = response_rx.try_recv();
            resume_tx.send(()).expect("resume scan");
            assert!(
                response_during_scan.is_err(),
                "watch registration returned before the initial scan completed"
            );
            response_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("watch response")
                .expect("watch registered");
        }
    }

    #[test]
    fn independent_file_registration_only_establishes_its_own_baseline() {
        assert_independent_registration_baseline(None);
    }

    #[test]
    fn independent_recursive_registration_only_establishes_its_own_baseline() {
        assert_independent_registration_baseline(Some(WatchMode::recursive()));
    }

    #[test]
    fn independent_non_recursive_registration_only_establishes_its_own_baseline() {
        assert_independent_registration_baseline(Some(WatchMode::non_recursive()));
    }

    fn assert_independent_registration_baseline(mode: Option<WatchMode>) {
        let tmpdir = testdir();
        let first = tmpdir.path().join("first");
        let second_root = tmpdir.path().join("second");
        let second = if let Some(mode) = mode {
            let file = if mode.recursive_mode.is_recursive() {
                second_root.join("nested").join("file")
            } else {
                second_root.join("file")
            };
            std::fs::create_dir_all(file.parent().expect("file parent"))
                .expect("create watched directory");
            file
        } else {
            second_root.clone()
        };
        std::fs::write(&first, "initial").expect("write first file");
        std::fs::write(&second, "initial").expect("write second file");

        let (events_tx, events_rx) = std::sync::mpsc::channel();
        let (scans_tx, scans_rx) = std::sync::mpsc::channel();
        let mut watcher = PollWatcher::with_initial_scan(
            events_tx,
            crate::Config::default()
                .with_compare_contents(true)
                .with_manual_polling(),
            scans_tx,
        )
        .expect("create watcher");

        watcher
            .watch(&first, WatchMode::recursive())
            .expect("watch first file");
        std::fs::write(&first, "changed").expect("change first file");
        watcher
            .watch(&second_root, mode.unwrap_or_else(WatchMode::recursive))
            .expect("watch second root");
        assert!(
            events_rx.try_recv().is_err(),
            "registration rescanned the first file"
        );
        let initial_scans = scans_rx
            .try_iter()
            .collect::<Result<Vec<_>, _>>()
            .expect("initial scans");
        let mut expected_scans = second
            .ancestors()
            .take_while(|path| path.starts_with(&second_root))
            .map(std::path::Path::to_path_buf)
            .collect::<Vec<_>>();
        expected_scans.push(first.clone());
        expected_scans.reverse();
        assert_eq!(initial_scans, expected_scans);

        std::fs::write(&second, "changed").expect("change second file");
        watcher.poll().expect("poll changes");
        watcher.wait_next_scan().expect("wait for changes");
        let mut changed = events_rx
            .try_iter()
            .flat_map(|event| {
                let event = event.expect("change event");
                assert!(matches!(event.kind, EventKind::Modify(_)));
                event.paths
            })
            .collect::<Vec<_>>();
        changed.sort();
        assert_eq!(changed, [first, second]);
    }

    #[test]
    fn create_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        watcher.watch_recursively(&tmpdir);
        watcher.watcher.wait_next_scan().expect("wait next scan");

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("Unable to create");

        rx.sleep_until_parent_contains(&path);
        rx.sleep_until_exists(&path);

        rx.wait_unordered_exact([
            expected(&path).create_file(),
            expected(tmpdir.path()).modify_meta_mtime().optional(),
        ]);
    }

    #[test]
    fn create_self_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");

        watcher.watch_nonrecursively(&path);
        watcher.watcher.wait_next_scan().expect("wait next scan");

        std::fs::File::create_new(&path).expect("create");

        rx.sleep_until_exists(&path);
        rx.wait_ordered_exact([expected(&path).create_file()]);
    }

    #[test]
    fn create_self_file_no_track() {
        let tmpdir = testdir();
        let (mut watcher, _) = watcher();

        let path = tmpdir.path().join("entry");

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
    fn create_self_file_nested() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry/nested");

        watcher.watch_nonrecursively(&path);
        watcher.watcher.wait_next_scan().expect("wait next scan");

        std::fs::create_dir_all(path.parent().unwrap()).expect("create");
        std::fs::File::create_new(&path).expect("create");

        rx.wait_ordered_exact([expected(&path).create_file()]);
    }

    #[test]
    fn create_dir() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        watcher.watch_recursively(&tmpdir);
        watcher.watcher.wait_next_scan().expect("wait next scan");

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("Unable to create");

        rx.sleep_until_parent_contains(&path);
        rx.sleep_until_exists(&path);

        rx.wait_unordered_exact([
            expected(&path).create_folder(),
            expected(tmpdir.path()).modify_meta_mtime().optional(),
        ]);
    }

    #[test]
    fn modify_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("Unable to create");

        rx.sleep_until_parent_contains(&path);

        watcher.watch_recursively(&tmpdir);
        watcher.watcher.wait_next_scan().expect("wait next scan");
        std::fs::write(&path, b"123").expect("Unable to write");

        assert!(
            rx.sleep_until(|| std::fs::read_to_string(&path).is_ok_and(|content| content == "123")),
            "the file wasn't modified"
        );
        rx.wait_unordered_exact([expected(&path).modify().multiple()]);
    }

    #[test]
    fn rename_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_entry");
        std::fs::File::create_new(&path).expect("Unable to create");

        rx.sleep_until_parent_contains(&path);

        watcher.watch_recursively(&tmpdir);

        watcher.watcher.wait_next_scan().expect("wait next scan");
        std::fs::rename(&path, &new_path).expect("Unable to remove");

        rx.sleep_while_exists(&path);
        rx.sleep_until_exists(&new_path);

        rx.sleep_while_parent_contains(&path);
        rx.sleep_until_parent_contains(&new_path);

        rx.wait_unordered_exact([
            expected(&path).remove_file(),
            expected(&new_path).create_file(),
            expected(tmpdir.path()).modify_meta_mtime().optional(),
        ]);
    }

    #[test]
    fn rename_self_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_nonrecursively(&path);
        watcher.watcher.wait_next_scan().expect("wait next scan");
        let new_path = tmpdir.path().join("renamed");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.sleep_while_exists(&path);
        rx.sleep_until_exists(&new_path);

        rx.wait_unordered_exact([expected(&path).remove_file()])
            .ensure_no_tail();

        std::fs::rename(&new_path, &path).expect("rename2");
        watcher.watcher.wait_next_scan().expect("wait next scan");

        rx.sleep_while_exists(&new_path);
        rx.sleep_until_exists(&path);

        rx.wait_unordered_exact([expected(&path).create_file()])
            .ensure_no_tail();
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
        watcher.watcher.wait_next_scan().expect("wait next scan");

        let new_path = tmpdir.path().join("renamed");

        std::fs::rename(&path, &new_path).expect("rename");

        rx.sleep_while_exists(&path);
        rx.sleep_until_exists(&new_path);

        #[cfg(target_family = "wasm")]
        sleep(Duration::from_millis(100));

        rx.wait_unordered_exact([
            expected(&path).modify_data_any().optional(),
            expected(&path).remove_file(),
        ])
        .ensure_no_tail();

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
        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("Unable to create");

        rx.sleep_until_parent_contains(&path);

        watcher.watch_recursively(&tmpdir);
        watcher.watcher.wait_next_scan().expect("wait next scan");

        std::fs::remove_file(&path).expect("Unable to remove");

        rx.sleep_while_exists(&path);
        rx.sleep_while_parent_contains(&path);

        rx.wait_unordered_exact([
            expected(&path).modify_data_any().optional(),
            expected(&path).remove_file(),
            expected(tmpdir.path()).modify_meta_mtime().optional(),
        ]);
    }

    #[test]
    fn delete_self_file() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("Unable to create");

        watcher.watch_nonrecursively(&path);
        watcher.watcher.wait_next_scan().expect("wait next scan");

        std::fs::remove_file(&path).expect("Unable to remove");

        rx.sleep_while_exists(&path);
        rx.wait_ordered_exact([
            expected(&path).modify_data_any().optional(),
            expected(&path).remove_file(),
        ]);

        std::fs::write(&path, "").expect("write");

        rx.sleep_until_exists(&path);
        rx.wait_ordered_exact([expected(&path).create_file()]);
    }

    #[test]
    fn delete_self_file_no_track() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("Unable to create");

        watcher.watch(
            &path,
            WatchMode {
                recursive_mode: RecursiveMode::NonRecursive,
                target_mode: TargetMode::NoTrack,
            },
        );
        watcher.watcher.wait_next_scan().expect("wait next scan");

        std::fs::remove_file(&path).expect("Unable to remove");

        rx.sleep_while_exists(&path);
        rx.wait_ordered_exact([
            expected(&path).modify_data_any().optional(),
            expected(&path).remove_file(),
        ]);

        #[cfg(target_family = "wasm")]
        sleep(Duration::from_millis(100));

        std::fs::write(&path, "").expect("write");

        rx.ensure_empty_with_wait();
    }

    #[test]
    fn create_write_overwrite() {
        let tmpdir = testdir();
        let (mut watcher, rx) = watcher();
        let overwritten_file = tmpdir.path().join("overwritten_file");
        let overwriting_file = tmpdir.path().join("overwriting_file");
        std::fs::write(&overwritten_file, "123").expect("write1");

        rx.sleep_until_parent_contains(&overwritten_file);
        rx.sleep_until_exists(&overwritten_file);

        watcher.watch_nonrecursively(&tmpdir);
        watcher.watcher.wait_next_scan().expect("wait next scan");

        std::fs::File::create(&overwriting_file).expect("create");
        std::fs::write(&overwriting_file, "321").expect("write2");
        std::fs::rename(&overwriting_file, &overwritten_file).expect("rename");

        rx.sleep_while_exists(&overwriting_file);
        rx.sleep_while_parent_contains(&overwriting_file);

        assert!(
            rx.sleep_until(
                || std::fs::read_to_string(&overwritten_file).is_ok_and(|cnt| cnt == "321")
            ),
            "file {overwritten_file:?} was not replaced"
        );

        rx.wait_unordered([expected(&overwritten_file).modify()]);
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

        // Complete a scan, then drain the replacement events before checking the next write.
        watcher.watcher.poll().expect("scan replacement");
        watcher.watcher.wait_next_scan().expect("wait for scan");
        for _ in rx.iter() {}

        std::fs::write(&watched_file, "updated").expect("update watched file");
        watcher.watcher.poll().expect("scan update");
        watcher.watcher.wait_next_scan().expect("wait for scan");
        let received_change = rx.iter().any(|event| {
            event.paths.iter().any(|path| path == &watched_file)
                && matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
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
}
