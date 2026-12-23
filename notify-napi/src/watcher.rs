use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    time::Duration,
};

use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi::{Status, Task, bindgen_prelude::*};
use napi_derive::napi;
use notify::{
    Config, Event, EventKind, PollWatcher, RecommendedWatcher, WatchMode, Watcher as _,
    event::{CreateKind, ModifyKind, RemoveKind, RenameMode},
};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache, new_debouncer_opt};

use crate::{IgnoredGlobs, ignored_globs, notify_error, path_string};

#[napi(object)]
pub struct WatcherEvent {
    pub kind: String,
    pub path: Option<String>,
    pub is_dir: Option<bool>,
    pub error: Option<String>,
}

#[napi(object)]
#[derive(Default)]
pub struct WatcherOptions {
    pub use_polling: Option<bool>,
    pub poll_interval: Option<u32>,
    pub compare_contents_for_polling: Option<bool>,
    pub use_debounce: Option<bool>,
    pub debounce_delay: Option<u32>,
    pub debounce_tick_rate: Option<u32>,
    pub follow_symlinks: Option<bool>,
    pub ignored: Option<Vec<String>>,
}

type WatcherCallback = ThreadsafeFunction<WatcherEvent, (), FnArgs<(WatcherEvent,)>, Status, false>;
type RecommendedDebouncer = Debouncer<RecommendedWatcher, RecommendedCache>;
type PollDebouncer = Debouncer<PollWatcher, RecommendedCache>;

enum Backend {
    Recommended(RecommendedWatcher),
    Poll(PollWatcher),
    DebouncedRecommended(RecommendedDebouncer),
    DebouncedPoll(PollDebouncer),
}

impl Backend {
    fn watch(&mut self, path: &Path) -> notify::Result<()> {
        match self {
            Self::Recommended(watcher) => watcher.watch(path, WatchMode::recursive()),
            Self::Poll(watcher) => watcher.watch(path, WatchMode::recursive()),
            Self::DebouncedRecommended(watcher) => watcher.watch(path, WatchMode::recursive()),
            Self::DebouncedPoll(watcher) => watcher.watch(path, WatchMode::recursive()),
        }
    }

    fn watch_multiple(&mut self, paths: &[&Path]) -> notify::Result<()> {
        match self {
            Self::Recommended(watcher) => watcher.watch_multiple(paths, WatchMode::recursive()),
            Self::Poll(watcher) => watcher.watch_multiple(paths, WatchMode::recursive()),
            Self::DebouncedRecommended(watcher) => {
                watcher.watch_multiple(paths, WatchMode::recursive())
            }
            Self::DebouncedPoll(watcher) => watcher.watch_multiple(paths, WatchMode::recursive()),
        }
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        match self {
            Self::Recommended(watcher) => watcher.unwatch(path),
            Self::Poll(watcher) => watcher.unwatch(path),
            Self::DebouncedRecommended(watcher) => watcher.unwatch(path),
            Self::DebouncedPoll(watcher) => watcher.unwatch(path),
        }
    }
}

#[derive(Default)]
struct WatchState {
    excluded: HashSet<PathBuf>,
    roots: HashMap<PathBuf, bool>,
}

impl WatchState {
    fn root_for(&self, path: &Path) -> Option<&Path> {
        self.roots
            .iter()
            .filter(|(root, is_dir)| path == root.as_path() || (**is_dir && path.starts_with(root)))
            .min_by_key(|(root, _)| root.components().count())
            .map(|(root, _)| root.as_path())
    }

    fn includes(&self, path: &Path, ignored: &IgnoredGlobs) -> bool {
        let Some(root) = self.root_for(path) else {
            return false;
        };
        if self.excluded.iter().any(|root| path.starts_with(root)) || ignored.is_match(path) {
            return false;
        }
        for ancestor in path.ancestors().skip(1) {
            if !ancestor.starts_with(root) {
                break;
            }
            if ignored.is_match(ancestor) && !ignored.is_excluded(path) {
                return false;
            }
        }
        true
    }
}

#[napi]
pub struct Watcher {
    core: Arc<WatcherCore>,
    callback: Arc<Mutex<Option<WatcherCallback>>>,
    ignored: Arc<IgnoredGlobs>,
}

struct WatcherCore {
    inner: Mutex<Option<Backend>>,
    state: Arc<Mutex<WatchState>>,
    canonicalize_paths: bool,
    pending: Mutex<Option<VecDeque<AddBatch>>>,
}

struct AddBatch {
    paths: Vec<PathBuf>,
    done: Sender<Result<()>>,
}

pub struct RegisterAdds {
    core: Arc<WatcherCore>,
    done: Receiver<Result<()>>,
}

#[napi]
impl Task for RegisterAdds {
    type Output = ();
    type JsValue = ();

    fn compute(&mut self) -> Result<()> {
        let mut backend = self.core.lock_backend()?;
        // Any worker can apply earlier batches while holding the backend lock.
        // This preserves submission order even when libuv starts tasks out of order.
        loop {
            match self.done.try_recv() {
                Ok(result) => return result,
                Err(TryRecvError::Disconnected) => return Err(watcher_closed()),
                Err(TryRecvError::Empty) => {}
            }
            let backend = backend.as_mut().ok_or_else(watcher_closed)?;
            let batch = self
                .core
                .lock_pending()?
                .as_mut()
                .and_then(VecDeque::pop_front)
                .ok_or_else(watcher_closed)?;
            self.core.apply_batch(backend, &batch);
        }
    }

    fn resolve(&mut self, _env: Env, output: ()) -> Result<()> {
        Ok(output)
    }
}

#[napi]
#[expect(
    clippy::needless_pass_by_value,
    reason = "napi requires owned strings for JavaScript arguments"
)]
impl Watcher {
    #[napi(constructor)]
    pub fn new(
        callback: Function<'_, FnArgs<(WatcherEvent,)>, ()>,
        options: Option<WatcherOptions>,
    ) -> Result<Self> {
        let callback = std::mem::ManuallyDrop::new(callback);
        let callback: WatcherCallback = callback
            .build_threadsafe_function::<WatcherEvent>()
            .build_callback(|context| {
                Ok(FnArgs {
                    data: (context.value,),
                })
            })?;
        let callback = Arc::new(Mutex::new(Some(callback)));
        let options = options.unwrap_or_default();
        let ignored = Arc::new(ignored_globs(
            options.ignored.as_deref().unwrap_or_default(),
        )?);
        let follow_symlinks = options.follow_symlinks.unwrap_or(true);
        let state = Arc::new(Mutex::new(WatchState::default()));

        let mut config = Config::default()
            .with_follow_symlinks(follow_symlinks)
            .with_compare_contents(options.compare_contents_for_polling.unwrap_or(false));
        if let Some(interval) = options.poll_interval {
            config = config.with_poll_interval(Duration::from_millis(u64::from(interval)));
        }
        if !ignored.is_empty() && !ignored.has_exclusions() {
            let ignored = Arc::clone(&ignored);
            config = config.with_ignored(move |path, _kind| ignored.is_match(path));
        }

        let use_polling = options.use_polling.unwrap_or(false) || cfg!(target_family = "wasm");
        let canonicalize_paths = follow_symlinks
            || (!use_polling
                && <RecommendedWatcher as notify::Watcher>::kind() == notify::WatcherKind::Fsevent);
        if use_polling && options.poll_interval.is_none() {
            config = config.with_poll_interval(Duration::from_millis(100));
        }
        let mut handler = event_handler(
            Arc::clone(&state),
            Arc::clone(&callback),
            Arc::clone(&ignored),
        );
        let backend = if options.use_debounce.unwrap_or(true) {
            let timeout = Duration::from_millis(u64::from(options.debounce_delay.unwrap_or(5)));
            let tick_rate = options
                .debounce_tick_rate
                .map(|rate| Duration::from_millis(u64::from(rate)));
            let handler = move |result: DebounceEventResult| match result {
                Ok(events) => {
                    for event in events {
                        handler(Ok(event.event));
                    }
                }
                Err(errors) => {
                    for error in errors {
                        handler(Err(error));
                    }
                }
            };
            if use_polling {
                Backend::DebouncedPoll(
                    new_debouncer_opt::<_, PollWatcher, RecommendedCache>(
                        timeout,
                        tick_rate,
                        handler,
                        RecommendedCache::new(),
                        config,
                    )
                    .map_err(|error| notify_error(&error))?,
                )
            } else {
                Backend::DebouncedRecommended(
                    new_debouncer_opt::<_, RecommendedWatcher, RecommendedCache>(
                        timeout,
                        tick_rate,
                        handler,
                        RecommendedCache::new(),
                        config,
                    )
                    .map_err(|error| notify_error(&error))?,
                )
            }
        } else if use_polling {
            Backend::Poll(PollWatcher::new(handler, config).map_err(|error| notify_error(&error))?)
        } else {
            Backend::Recommended(
                RecommendedWatcher::new(handler, config).map_err(|error| notify_error(&error))?,
            )
        };

        Ok(Self {
            core: Arc::new(WatcherCore {
                inner: Mutex::new(Some(backend)),
                state,
                canonicalize_paths,
                pending: Mutex::new(Some(VecDeque::new())),
            }),
            callback,
            ignored,
        })
    }

    /// Queue paths for registration on a worker. The promise resolves after registration.
    #[napi]
    pub fn add(&self, paths: Vec<String>) -> Result<AsyncTask<RegisterAdds>> {
        let paths = paths
            .into_iter()
            .map(|path| {
                let path = PathBuf::from(path);
                if path.is_absolute() {
                    Ok(path)
                } else {
                    Ok(std::env::current_dir()?.join(path))
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let (done, result) = mpsc::channel();
        self.core
            .lock_pending()?
            .as_mut()
            .ok_or_else(watcher_closed)?
            .push_back(AddBatch { paths, done });
        Ok(AsyncTask::new(RegisterAdds {
            core: Arc::clone(&self.core),
            done: result,
        }))
    }

    /// Register paths before returning, after previously queued additions.
    #[napi]
    pub fn add_sync(&self, paths: Vec<String>) -> Result<()> {
        let mut backend = self.core.lock_backend()?;
        let backend = backend.as_mut().ok_or_else(watcher_closed)?;
        self.core.apply_pending(backend)?;
        self.core.register(backend, &paths)
    }

    #[napi]
    pub fn remove(&self, paths: Vec<String>) -> Result<()> {
        let mut backend = self.core.lock_backend()?;
        let backend = backend.as_mut().ok_or_else(watcher_closed)?;
        self.core.apply_pending(backend)?;
        for path in paths {
            let path = self.core.normalize_path(Path::new(&path))?;
            let roots = self
                .core
                .lock_state()?
                .roots
                .keys()
                .filter(|root| root.starts_with(&path))
                .cloned()
                .collect::<Vec<_>>();
            for root in roots {
                let is_dir = self.core.lock_state()?.roots.remove(&root);
                if let Err(error) = backend.unwatch(&root) {
                    if let Some(is_dir) = is_dir {
                        self.core.lock_state()?.roots.insert(root, is_dir);
                    }
                    return Err(notify_error(&error));
                }
            }
            self.core.lock_state()?.excluded.insert(path);
        }
        Ok(())
    }

    #[napi]
    pub fn is_watched(
        &self,
        path: String,
        is_ignored: Option<Function<'_, String, bool>>,
    ) -> Result<bool> {
        if self.core.lock_pending()?.is_none() {
            return Ok(false);
        }
        let path = Path::new(&path);
        let absolute = absolute_path(path)?;
        let canonical = self.core.normalize_path(path)?;
        let state = self.core.lock_state()?;
        // Polling reports followed links beneath a directory root under their
        // alias. A symlink supplied as a root uses its canonical path instead.
        let path = if state.root_for(&absolute).is_some() {
            absolute
        } else {
            canonical
        };
        if !state.includes(&path, &self.ignored) {
            return Ok(false);
        }
        drop(state);
        // Evaluate JS ignores on the normalized path, on the caller's thread.
        match is_ignored {
            Some(is_ignored) => Ok(!is_ignored.call(path_string(path))?),
            None => Ok(true),
        }
    }

    #[napi]
    pub fn close(&self) -> Result<()> {
        self.core.lock_pending()?.take();
        self.callback
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "callback lock poisoned"))?
            .take();
        self.core.lock_backend()?.take();
        Ok(())
    }

    #[napi(js_name = "ref")]
    pub fn refer(&self, env: Env) -> Result<()> {
        #[expect(deprecated)]
        {
            self.callback
                .lock()
                .map_err(|_| Error::new(Status::GenericFailure, "callback lock poisoned"))?
                .as_mut()
                .ok_or_else(|| Error::new(Status::GenericFailure, "watcher is closed"))?
                .refer(&env)
        }
    }

    #[napi]
    pub fn unref(&self, env: Env) -> Result<()> {
        #[expect(deprecated)]
        {
            self.callback
                .lock()
                .map_err(|_| Error::new(Status::GenericFailure, "callback lock poisoned"))?
                .as_mut()
                .ok_or_else(|| Error::new(Status::GenericFailure, "watcher is closed"))?
                .unref(&env)
        }
    }
}

impl WatcherCore {
    fn apply_batch(&self, backend: &mut Backend, batch: &AddBatch) {
        let result = self.register(backend, &batch.paths);
        let _ = batch.done.send(result);
    }

    fn apply_pending(&self, backend: &mut Backend) -> Result<()> {
        let pending = std::mem::take(self.lock_pending()?.as_mut().ok_or_else(watcher_closed)?);
        for batch in pending {
            self.apply_batch(backend, &batch);
        }
        Ok(())
    }

    fn register(&self, backend: &mut Backend, paths: &[impl AsRef<Path>]) -> Result<()> {
        if paths.len() <= 1 {
            for path in paths {
                self.add_path(backend, &self.normalize_path(path.as_ref())?)?;
            }
            return Ok(());
        }

        let mut normalized = Vec::with_capacity(paths.len());
        let normalization = paths.iter().try_for_each(|path| {
            normalized.push(self.normalize_path(path.as_ref())?);
            Ok(())
        });
        let roots = {
            let state = self.lock_state()?;
            let mut pending = HashSet::new();
            normalized
                .iter()
                .map(PathBuf::as_path)
                .filter(|path| {
                    !path.ancestors().any(|ancestor| {
                        state.roots.contains_key(ancestor) || pending.contains(ancestor)
                    }) && pending.insert(*path)
                })
                .collect::<Vec<_>>()
        };

        // Commit without holding the state lock, since backend callbacks read it.
        // Retry a failed batch in input order to retain any successful prefix.
        if !roots.is_empty() && backend.watch_multiple(&roots).is_err() {
            for path in &normalized {
                self.add_path(backend, path)?;
            }
            return normalization;
        }

        let mut state = self.lock_state()?;
        for path in roots {
            state.roots.insert(path.to_owned(), path.is_dir());
        }
        state
            .excluded
            .retain(|excluded| !normalized.iter().any(|path| path.starts_with(excluded)));
        normalization
    }

    fn add_path(&self, backend: &mut Backend, path: &Path) -> Result<()> {
        let mut state = self.lock_state()?;
        if !path.ancestors().any(|root| state.roots.contains_key(root)) {
            // Registration can wait for a backend thread that reads the watch state.
            drop(state);
            backend.watch(path).map_err(|error| notify_error(&error))?;
            state = self.lock_state()?;
            state.roots.insert(path.to_owned(), path.is_dir());
        }
        state
            .excluded
            .retain(|excluded| !path.starts_with(excluded));
        Ok(())
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, WatchState>> {
        self.state
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "watch state lock poisoned"))
    }

    fn lock_backend(&self) -> Result<std::sync::MutexGuard<'_, Option<Backend>>> {
        self.inner
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "watcher lock poisoned"))
    }

    fn lock_pending(&self) -> Result<std::sync::MutexGuard<'_, Option<VecDeque<AddBatch>>>> {
        self.pending
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "watch queue lock poisoned"))
    }

    fn normalize_path(&self, path: &Path) -> Result<PathBuf> {
        let path = absolute_path(path)?;
        Ok(if self.canonicalize_paths {
            canonicalize_path(&path)
        } else {
            path
        })
    }
}

fn watcher_closed() -> Error {
    Error::new(Status::GenericFailure, "watcher is closed")
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    let absolute;
    let path = if path.is_absolute() {
        path
    } else {
        absolute = std::env::current_dir()?.join(path);
        &absolute
    };
    let mut absolute = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                absolute.pop();
            }
            _ => absolute.push(component.as_os_str()),
        }
    }
    Ok(absolute)
}

fn event_handler(
    state: Arc<Mutex<WatchState>>,
    callback: Arc<Mutex<Option<WatcherCallback>>>,
    ignored: Arc<IgnoredGlobs>,
) -> impl FnMut(notify::Result<Event>) + Send + 'static {
    move |result| {
        let output = match result {
            Ok(event) => {
                let Ok(state) = state.lock() else {
                    return;
                };
                translate_event(&event)
                    .into_iter()
                    .filter(|event| {
                        event
                            .path
                            .as_ref()
                            .is_some_and(|path| state.includes(Path::new(path), &ignored))
                    })
                    .collect::<Vec<_>>()
            }
            Err(error) => vec![WatcherEvent {
                kind: "error".to_string(),
                path: error.paths.first().map(path_string),
                is_dir: None,
                error: Some(error.to_string()),
            }],
        };
        let Ok(callback) = callback.lock() else {
            return;
        };
        if let Some(callback) = callback.as_ref() {
            for event in output {
                let _ = callback.call(event, ThreadsafeFunctionCallMode::NonBlocking);
            }
        }
    }
}

fn translate_event(event: &Event) -> Vec<WatcherEvent> {
    // libuv and Node.js fs.watch() do not reconstruct missed native events.
    // Likewise, ignore notify's rescan requests after event loss.
    if event.need_rescan() {
        return Vec::new();
    }

    let rename_directory = if event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::Both)) {
        event.paths.get(1).map(|path| path.is_dir())
    } else {
        None
    };
    event
        .paths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| {
            let (kind, is_dir) = match event.kind {
                EventKind::Create(kind) => {
                    let is_dir =
                        kind == CreateKind::Folder || (kind != CreateKind::File && path.is_dir());
                    (if is_dir { "addDir" } else { "add" }, is_dir)
                }
                EventKind::Remove(kind) => {
                    let is_dir = kind == RemoveKind::Folder;
                    (if is_dir { "unlinkDir" } else { "unlink" }, is_dir)
                }
                EventKind::Modify(ModifyKind::Name(mode)) => {
                    let is_dir = rename_directory.unwrap_or_else(|| path.is_dir());
                    let removed = match mode {
                        RenameMode::From => true,
                        RenameMode::To => false,
                        RenameMode::Both => index == 0,
                        _ => !path.exists(),
                    };
                    (
                        match (removed, is_dir) {
                            (true, true) => "unlinkDir",
                            (true, false) => "unlink",
                            (false, true) => "addDir",
                            (false, false) => "add",
                        },
                        is_dir,
                    )
                }
                EventKind::Any => ("change", path.is_dir()),
                EventKind::Modify(_) if !path.is_dir() => ("change", false),
                _ => return None,
            };
            Some(WatcherEvent {
                kind: kind.to_string(),
                path: Some(path_string(path)),
                is_dir: Some(is_dir),
                error: None,
            })
        })
        .collect()
}

fn canonicalize_path(path: &Path) -> PathBuf {
    if let Ok(path) = dunce::canonicalize(path) {
        return path;
    }
    let mut current = path;
    let mut suffix = Vec::new();
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(mut canonical) = dunce::canonicalize(parent) {
            for name in suffix.iter().rev() {
                canonical.push(name);
            }
            return canonical;
        }
        current = parent;
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescan_requests_do_not_emit_file_changes() {
        for kind in [
            EventKind::Any,
            EventKind::Modify(ModifyKind::Any),
            EventKind::Other,
        ] {
            let event = Event::new(kind)
                .set_flag(notify::event::Flag::Rescan)
                .add_path(PathBuf::from("/project"));
            assert!(translate_event(&event).is_empty());
        }
    }

    #[test]
    fn modify_and_remove_events_map_to_change_and_unlink() {
        let path = PathBuf::from("/missing/entry.js");
        let changed =
            translate_event(&Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.clone()));
        assert_eq!(changed[0].kind, "change");
        let removed = translate_event(
            &Event::new(EventKind::Remove(RemoveKind::File)).add_path(path.clone()),
        );
        assert_eq!(removed[0].kind, "unlink");
        let removed_directory =
            translate_event(&Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(path));
        assert_eq!(removed_directory[0].kind, "unlinkDir");
    }

    #[test]
    fn paired_renames_emit_both_sides_in_order() {
        let events = translate_event(
            &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(PathBuf::from("/missing/before.js"))
                .add_path(PathBuf::from("/missing/after.js")),
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, "unlink");
        assert_eq!(events[1].kind, "add");
    }
}
