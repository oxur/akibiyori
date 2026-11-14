//! Local, single-project live preview built on the real site pipeline.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use sha2::Digest;

use crate::config::Config;
use crate::{BuildOptions, Error, GenerationOptions, build_with_options};

mod output;

use output::{GenerationDirectory, OutputSession};

/// Configuration for a blocking local preview service.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    build: BuildOptions,
    generation: GenerationOptions,
    address: SocketAddr,
    assets: Option<PathBuf>,
    watch: bool,
}

impl ServeOptions {
    /// Create preview options from the same build inputs used by [`crate::build`].
    pub fn new(build: BuildOptions) -> Self {
        Self {
            build,
            generation: GenerationOptions::default(),
            address: SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8000),
            assets: None,
            watch: true,
        }
    }

    /// Set generation options used for each build.
    pub fn with_generation_options(mut self, generation: GenerationOptions) -> Self {
        self.generation = generation;
        self
    }

    /// Bind the preview listener to this numeric address.
    pub fn with_address(mut self, address: SocketAddr) -> Self {
        self.address = address;
        self
    }

    /// Merge this directory's noncolliding files into the public `assets/` tree after each build.
    pub fn with_assets(mut self, assets: PathBuf) -> Self {
        self.assets = Some(assets);
        self
    }

    /// Disable input watching; the initial site is still built and served.
    pub fn without_watch(mut self) -> Self {
        self.watch = false;
        self
    }
}

/// Shared cancellation handle for [`serve`].
#[derive(Debug, Clone, Default)]
pub struct PreviewControl(Arc<AtomicBool>);

impl PreviewControl {
    /// Request that the preview service stop after its active synchronous work.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// A state transition emitted by the local preview service.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum PreviewEvent {
    /// The first complete site is available.
    Ready {
        url: String,
        address: SocketAddr,
        site_root: PathBuf,
    },
    /// A complete replacement site has been published.
    Rebuilt { site_root: PathBuf },
    /// A later authored-input build failed; the last successful site remains available.
    BuildFailed { message: String },
}

struct PublishedGeneration {
    root: PathBuf,
    id: String,
    entry_route: String,
}

/// Build and serve one project until cancellation or a fatal service error.
///
/// The first build must succeed; otherwise this returns an error without emitting
/// an event. Later input failures are reported with `BuildFailed`, and the last
/// complete site remains available. Cancellation can wait for a synchronous
/// engine build or an HTTP response whose peer has stopped reading.
pub fn serve<F>(
    options: &ServeOptions,
    control: &PreviewControl,
    mut on_event: F,
) -> Result<(), Error>
where
    F: FnMut(PreviewEvent),
{
    let mut output = OutputSession::open(
        &options.build.output,
        &options.build,
        options.assets.as_deref(),
        &options.generation,
    )?;
    let (event_tx, event_rx) = mpsc::sync_channel(256);
    let dirty_overflow = Arc::new(AtomicBool::new(false));
    let watcher_error = Arc::new(Mutex::new(None::<Arc<notify::Error>>));
    let (mut watcher, mut declarations, mut registered_watches) = if options.watch {
        let callback_tx = event_tx.clone();
        let callback_overflow = dirty_overflow.clone();
        let callback_error = watcher_error.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| match event {
                Ok(event) if event_kind_is_relevant(&event.kind) => {
                    if callback_tx.try_send(WatchMessage::Event(event)).is_err() {
                        callback_overflow.store(true, Ordering::Release);
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    let error = Arc::new(error);
                    if callback_tx
                        .try_send(WatchMessage::Error(error.clone()))
                        .is_err()
                        && let Ok(mut slot) = callback_error.lock()
                    {
                        *slot = Some(error);
                    }
                }
            },
            notify::Config::default(),
        )
        .map_err(|e| Error::Invalid(format!("failed to create input watcher: {e}")))?;
        let graph = register_inputs(
            &options.build,
            options.assets.as_deref(),
            &options.generation,
        )?;
        let registered = apply_watches(&mut watcher, &graph.watch_dirs, &BTreeMap::new())?;
        (Some(watcher), graph, registered)
    } else {
        (None, InputGraph::default(), BTreeMap::new())
    };

    if control.is_cancelled() {
        return Ok(());
    }
    let listener = TcpListener::bind(options.address).map_err(|e| {
        Error::Invalid(format!(
            "failed to bind preview address {}: {e}",
            options.address
        ))
    })?;
    // Construct TinyHTTP before Ready. Its own accept loop is real and already
    // initialized before the service announces a usable address.
    let server = tiny_http::Server::from_listener(listener, None)
        .map_err(|e| Error::Invalid(format!("failed to initialize preview HTTP server: {e}")))?;
    let address = server.server_addr().to_ip().ok_or_else(|| {
        Error::Invalid("preview HTTP server did not bind a numeric socket address".into())
    })?;

    let first_directory = output.create_generation()?;
    let first_result = build_generation_in(options, &first_directory);
    if control.is_cancelled() {
        output.prune(&BTreeSet::new())?;
        return Ok(());
    }
    let first = match first_result {
        Ok(generation) => generation,
        Err(error) => {
            let record = output.record_failure(&first_directory.id);
            let prune = output.prune(&BTreeSet::new());
            return combine_results(Err(error), record.and(prune));
        }
    };
    if options.watch {
        let after_initial = register_inputs(
            &options.build,
            options.assets.as_deref(),
            &options.generation,
        )?;
        if declarations.observation != after_initial.observation {
            dirty_overflow.store(true, Ordering::Release);
        }
        if let Some(native) = watcher.as_mut() {
            registered_watches =
                apply_watches(native, &after_initial.watch_dirs, &registered_watches)?;
        }
        declarations = after_initial;
    }
    if let Ok(mut slot) = watcher_error.lock()
        && let Some(error) = slot.take()
    {
        return Err(Error::Invalid(format!(
            "preview input watcher failed before initial build completed: {}",
            error
        )));
    }
    if control.is_cancelled() {
        output.prune(&BTreeSet::new())?;
        return Ok(());
    }
    output.record_success(&first.id)?;
    output.prune(&BTreeSet::new())?;

    let first_arc = Arc::new(first);
    let first_site_root = first_arc.root.clone();
    let first_route = first_arc.entry_route.clone();
    let published = Arc::new(RwLock::new(first_arc.clone()));
    let mut generations = vec![Arc::downgrade(&first_arc)];
    drop(first_arc);
    let http_published = published.clone();
    let http_cancel = control.clone();
    let (http_error_tx, http_error_rx) = mpsc::channel();
    let http_base = options.build.base_path.clone();
    let mut lifetime = ServiceLifetime::new(control.clone(), watcher, output, registered_watches);
    let http_thread = thread::Builder::new()
        .name("akibiyori-preview-http".into())
        .spawn(move || {
            let result = http_loop(server, http_published, http_cancel, http_base);
            if let Err(error) = &result {
                let _ = http_error_tx.send(error.clone());
            }
            result
        })
        .map_err(|e| Error::Invalid(format!("failed to start preview HTTP worker: {e}")))?;
    lifetime.set_http_thread(http_thread);
    let root_url = public_url(address, &options.build.base_path, &first_route);
    on_event(PreviewEvent::Ready {
        url: root_url,
        address,
        site_root: first_site_root,
    });

    let primary = preview_loop(PreviewLoop {
        options,
        control,
        published: &published,
        lifetime: &mut lifetime,
        declarations: &mut declarations,
        generations: &mut generations,
        event_rx,
        dirty_overflow,
        watcher_error,
        http_error_rx,
        on_event: &mut on_event,
    });
    let cleanup = lifetime.shutdown();
    combine_results(primary, cleanup)
}

struct PreviewLoop<'a, F> {
    options: &'a ServeOptions,
    control: &'a PreviewControl,
    published: &'a Arc<RwLock<Arc<PublishedGeneration>>>,
    lifetime: &'a mut ServiceLifetime,
    declarations: &'a mut InputGraph,
    generations: &'a mut Vec<std::sync::Weak<PublishedGeneration>>,
    event_rx: mpsc::Receiver<WatchMessage>,
    dirty_overflow: Arc<AtomicBool>,
    watcher_error: Arc<Mutex<Option<Arc<notify::Error>>>>,
    http_error_rx: mpsc::Receiver<String>,
    on_event: &'a mut F,
}

fn preview_loop<F>(session: PreviewLoop<'_, F>) -> Result<(), Error>
where
    F: FnMut(PreviewEvent),
{
    let PreviewLoop {
        options,
        control,
        published,
        lifetime,
        declarations,
        generations,
        event_rx,
        dirty_overflow,
        watcher_error,
        http_error_rx,
        on_event,
    } = session;
    let mut last_good_graph = declarations.clone();
    let mut observed = declarations.observation.clone();
    let mut next_reconcile = Instant::now() + Duration::from_millis(200);
    loop {
        if control.is_cancelled() {
            break;
        }
        if let Ok(error) = http_error_rx.try_recv() {
            return Err(Error::Invalid(format!(
                "preview HTTP worker failed: {error}"
            )));
        }
        if let Ok(mut slot) = watcher_error.lock()
            && let Some(error) = slot.take()
        {
            return Err(Error::Invalid(format!(
                "preview input watcher failed: {}",
                error
            )));
        }

        let mut changed = dirty_overflow.swap(false, Ordering::AcqRel);
        if options.watch && Instant::now() >= next_reconcile {
            let current = register_inputs(
                &options.build,
                options.assets.as_deref(),
                &options.generation,
            )?;
            changed = current.observation != observed;
            lifetime.update_watches(&current.watch_dirs)?;
            *declarations = current;
            next_reconcile = Instant::now() + Duration::from_millis(200);
        }
        if !changed {
            let timeout = if options.watch {
                next_reconcile
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(200))
            } else {
                Duration::from_millis(200)
            };
            match event_rx.recv_timeout(timeout) {
                Ok(WatchMessage::Error(error)) => {
                    if expected_watch_race(&error) {
                        let current = register_inputs(
                            &options.build,
                            options.assets.as_deref(),
                            &options.generation,
                        )?;
                        changed = current.observation != observed;
                        lifetime.update_watches(&current.watch_dirs)?;
                        *declarations = current;
                    } else {
                        return Err(Error::Invalid(format!(
                            "preview input watcher failed: {:?} (paths: {:?})",
                            error.kind, error.paths
                        )));
                    }
                }
                Ok(WatchMessage::Event(event)) => {
                    if !event_is_relevant(&event, declarations) {
                        continue;
                    }
                    let current = register_inputs(
                        &options.build,
                        options.assets.as_deref(),
                        &options.generation,
                    )?;
                    changed = current.observation != observed;
                    lifetime.update_watches(&current.watch_dirs)?;
                    *declarations = current;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) if options.watch => {
                    return Err(Error::Invalid(
                        "preview input event channel closed unexpectedly".into(),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !changed {
            continue;
        }

        // Coalesce a bounded save burst from the first relevant hint. Reconcile
        // on its own monotonic deadline even if unrelated events keep arriving.
        let debounce_deadline = Instant::now() + Duration::from_millis(200);
        while !control.is_cancelled() && Instant::now() < debounce_deadline {
            if options.watch && Instant::now() >= next_reconcile {
                let current = register_inputs(
                    &options.build,
                    options.assets.as_deref(),
                    &options.generation,
                )?;
                changed = current.observation != observed;
                lifetime.update_watches(&current.watch_dirs)?;
                *declarations = current;
                next_reconcile = Instant::now() + Duration::from_millis(200);
            }
            let wait = debounce_deadline
                .saturating_duration_since(Instant::now())
                .min(next_reconcile.saturating_duration_since(Instant::now()))
                .min(Duration::from_millis(200));
            match event_rx.recv_timeout(wait) {
                Ok(WatchMessage::Error(error)) => {
                    if expected_watch_race(&error) {
                        let current = register_inputs(
                            &options.build,
                            options.assets.as_deref(),
                            &options.generation,
                        )?;
                        changed = current.observation != observed;
                        lifetime.update_watches(&current.watch_dirs)?;
                        *declarations = current;
                    } else {
                        return Err(Error::Invalid(format!(
                            "preview input watcher failed: {:?} (paths: {:?})",
                            error.kind, error.paths
                        )));
                    }
                }
                Ok(WatchMessage::Event(event)) if event_is_relevant(&event, declarations) => {
                    let current = register_inputs(
                        &options.build,
                        options.assets.as_deref(),
                        &options.generation,
                    )?;
                    changed = current.observation != observed;
                    lifetime.update_watches(&current.watch_dirs)?;
                    *declarations = current;
                }
                Ok(WatchMessage::Event(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) if options.watch => {
                    return Err(Error::Invalid(
                        "preview input event channel closed unexpectedly".into(),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if control.is_cancelled() {
            break;
        }
        if !changed {
            continue;
        }

        let attempt_graph = register_inputs(
            &options.build,
            options.assets.as_deref(),
            &options.generation,
        )?;
        let recovery_graph = last_good_graph.union(&attempt_graph);
        lifetime.update_watches(&recovery_graph.watch_dirs)?;
        *declarations = recovery_graph;
        let directory = lifetime
            .output
            .as_ref()
            .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
            .create_generation()?;
        let result = build_generation_in(options, &directory);
        if control.is_cancelled() {
            lifetime
                .output
                .as_ref()
                .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                .prune(&pinned_generation_ids(generations))?;
            break;
        }
        let after_build = register_inputs(
            &options.build,
            options.assets.as_deref(),
            &options.generation,
        )?;
        let changed_during_build = attempt_graph.observation != after_build.observation;
        match result {
            Ok(next) => {
                lifetime
                    .output
                    .as_mut()
                    .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                    .record_success(&next.id)?;
                lifetime
                    .output
                    .as_ref()
                    .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                    .prune(&pinned_generation_ids(generations))?;
                let next_arc = Arc::new(next);
                let old = {
                    let mut state = published.write().map_err(|_| {
                        Error::Invalid("preview publication state was poisoned".into())
                    })?;
                    std::mem::replace(&mut *state, next_arc.clone())
                };
                generations.push(Arc::downgrade(&old));
                last_good_graph = attempt_graph.clone();
                lifetime.update_watches(&attempt_graph.watch_dirs)?;
                *declarations = attempt_graph.clone();
                observed = after_build.observation;
                on_event(PreviewEvent::Rebuilt {
                    site_root: next_arc.root.clone(),
                });
                generations.retain(|generation| generation.strong_count() > 0);
            }
            Err(error) => {
                lifetime
                    .output
                    .as_mut()
                    .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                    .record_failure(&directory.id)?;
                // Advance to the post-failure filesystem state so an unchanged
                // invalid author input does not trigger repeated builds.
                let latest = register_inputs(
                    &options.build,
                    options.assets.as_deref(),
                    &options.generation,
                )?;
                observed = latest.observation.clone();
                *declarations = last_good_graph.union(&latest);
                lifetime.update_watches(&declarations.watch_dirs)?;
                on_event(PreviewEvent::BuildFailed {
                    message: error.to_string(),
                });
                lifetime
                    .output
                    .as_ref()
                    .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                    .prune(&pinned_generation_ids(generations))?;
            }
        }
        if changed_during_build {
            dirty_overflow.store(true, Ordering::Release);
        }
        next_reconcile = Instant::now() + Duration::from_millis(200);
    }
    Ok(())
}

struct ServiceLifetime {
    control: PreviewControl,
    watcher: Option<RecommendedWatcher>,
    watched_paths: BTreeMap<PathBuf, DirectoryIdentity>,
    http_thread: Option<thread::JoinHandle<Result<(), String>>>,
    output: Option<OutputSession>,
}

impl ServiceLifetime {
    fn new(
        control: PreviewControl,
        watcher: Option<RecommendedWatcher>,
        output: OutputSession,
        watched_paths: BTreeMap<PathBuf, DirectoryIdentity>,
    ) -> Self {
        Self {
            control,
            watcher,
            watched_paths,
            http_thread: None,
            output: Some(output),
        }
    }

    fn set_http_thread(&mut self, thread: thread::JoinHandle<Result<(), String>>) {
        self.http_thread = Some(thread);
    }

    fn update_watches(&mut self, next: &BTreeMap<PathBuf, DirectoryIdentity>) -> Result<(), Error> {
        if let Some(watcher) = self.watcher.as_mut() {
            self.watched_paths = apply_watches(watcher, next, &self.watched_paths)?;
        }
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), Error> {
        self.control.cancel();
        drop(self.watcher.take());
        let worker_result = if let Some(worker) = self.http_thread.take() {
            match worker.join() {
                Ok(result) => result.map_err(|error| {
                    Error::Invalid(format!("preview HTTP worker failed: {error}"))
                }),
                Err(_) => Err(Error::Invalid("preview HTTP worker panicked".into())),
            }
        } else {
            Ok(())
        };
        self.output.take();
        worker_result
    }
}

impl Drop for ServiceLifetime {
    fn drop(&mut self) {
        self.control.cancel();
        drop(self.watcher.take());
        if let Some(worker) = self.http_thread.take() {
            let _ = worker.join();
        }
        self.output.take();
    }
}

fn combine_results(primary: Result<(), Error>, cleanup: Result<(), Error>) -> Result<(), Error> {
    match (primary, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(primary), Err(cleanup)) => Err(Error::PreviewCleanup {
            primary: Box::new(primary),
            cleanup: cleanup.to_string(),
        }),
    }
}

fn pinned_generation_ids(generations: &[std::sync::Weak<PublishedGeneration>]) -> BTreeSet<String> {
    generations
        .iter()
        .filter_map(|weak| {
            let generation = weak.upgrade()?;
            (Arc::strong_count(&generation) > 1).then(|| generation.id.clone())
        })
        .collect()
}

fn public_url(address: SocketAddr, base_path: &str, route: &str) -> String {
    format!(
        "http://{address}{base_path}{}",
        if route.starts_with('/') {
            route.to_owned()
        } else {
            format!("/{route}")
        }
    )
}

#[derive(Debug)]
enum WatchMessage {
    Event(notify::Event),
    Error(Arc<notify::Error>),
}

fn build_generation_in(
    options: &ServeOptions,
    directory: &GenerationDirectory,
) -> Result<PublishedGeneration, Error> {
    let mut build = options.build.clone();
    build.output = directory.root.join("build");
    let report = build_with_options(&build, &options.generation)?;
    if let Some(assets) = &options.assets {
        copy_assets(assets, &report.served_dir, &options.build.output)?;
    }
    let entry_route = generated_entry_route(&report.source_dir)?;
    Ok(PublishedGeneration {
        root: report.served_dir,
        id: directory.id.clone(),
        entry_route,
    })
}

#[derive(serde::Deserialize)]
struct GeneratedManifest {
    authored_routes: Vec<String>,
}

fn generated_entry_route(source: &Path) -> Result<String, Error> {
    let manifest = source.join("_data/akibiyori-manifest.json");
    let bytes = fs::read(&manifest).map_err(|e| Error::read(&manifest, e))?;
    let manifest: GeneratedManifest = serde_json::from_slice(&bytes).map_err(|e| {
        Error::Invalid(format!(
            "invalid generated route manifest {}: {e}",
            manifest.display()
        ))
    })?;
    Ok(manifest
        .authored_routes
        .iter()
        .find(|route| route.as_str() == "/")
        .cloned()
        .or_else(|| manifest.authored_routes.first().cloned())
        .unwrap_or_else(|| "/search/".into()))
}

fn copy_assets(source: &Path, served: &Path, output_root: &Path) -> Result<(), Error> {
    let meta = fs::symlink_metadata(source).map_err(|e| Error::read(source, e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::Invalid(
            "preview assets must be a real directory".into(),
        ));
    }
    output::validate_asset_output_boundary(output_root, source)?;
    let destination = served.join("assets");
    validate_asset_merge(source, &destination)?;
    copy_tree(source, &destination)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AssetEntryKind {
    File,
    Directory,
}

fn validate_asset_merge(source: &Path, generated: &Path) -> Result<(), Error> {
    let mut staged_entries = BTreeMap::new();
    collect_asset_entries(
        source,
        Path::new(""),
        &mut staged_entries,
        &mut BTreeMap::new(),
    )?;
    let mut generated_entries = BTreeMap::new();
    match fs::symlink_metadata(generated) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            collect_asset_entries(
                generated,
                Path::new(""),
                &mut generated_entries,
                &mut BTreeMap::new(),
            )?;
        }
        Ok(_) => {
            return Err(Error::Invalid(format!(
                "preview asset directory collides with generated output: {}",
                generated.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::read(generated, error)),
    }

    let mut folded_generated = BTreeMap::new();
    for (relative, kind) in &generated_entries {
        folded_generated.insert(ascii_fold_path(relative), (relative, kind));
    }
    for (relative, kind) in &staged_entries {
        let folded = ascii_fold_path(relative);
        if let Some((generated_relative, generated_kind)) = folded_generated.get(&folded) {
            let same_spelling = relative == *generated_relative;
            if !same_spelling || *kind != **generated_kind || *kind != AssetEntryKind::Directory {
                return Err(Error::Invalid(format!(
                    "preview asset path collides with generated asset: {}",
                    generated.join(generated_relative).display()
                )));
            }
        }
    }
    Ok(())
}

fn collect_asset_entries(
    root: &Path,
    relative: &Path,
    entries: &mut BTreeMap<PathBuf, AssetEntryKind>,
    folded_paths: &mut BTreeMap<String, PathBuf>,
) -> Result<(), Error> {
    let directory = root.join(relative);
    for entry in fs::read_dir(&directory).map_err(|e| Error::read(&directory, e))? {
        let entry = entry.map_err(|e| Error::read(&directory, e))?;
        let child = relative.join(entry.file_name());
        let path = root.join(&child);
        let metadata = fs::symlink_metadata(&path).map_err(|e| Error::read(&path, e))?;
        if metadata.file_type().is_symlink() {
            return Err(Error::Invalid(format!(
                "preview assets cannot contain symlinks: {}",
                path.display()
            )));
        }
        let kind = if metadata.is_dir() {
            AssetEntryKind::Directory
        } else if metadata.is_file() {
            AssetEntryKind::File
        } else {
            return Err(Error::Invalid(format!(
                "unsupported preview asset: {}",
                path.display()
            )));
        };
        let folded = ascii_fold_path(&child);
        if let Some(existing) = folded_paths.get(&folded)
            && existing != &child
        {
            return Err(Error::Invalid(format!(
                "preview asset tree contains ASCII case-folded path collision: {}",
                path.display()
            )));
        }
        folded_paths.insert(folded, child.clone());
        entries.insert(child.clone(), kind);
        if kind == AssetEntryKind::Directory {
            collect_asset_entries(root, &child, entries, folded_paths)?;
        }
    }
    Ok(())
}

fn ascii_fold_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(Error::Invalid(format!(
                "preview asset path collides with a generated non-directory: {}",
                destination.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(destination).map_err(|e| Error::write(destination, e))?;
        }
        Err(error) => return Err(Error::read(destination, error)),
    }
    for entry in fs::read_dir(source).map_err(|e| Error::read(source, e))? {
        let entry = entry.map_err(|e| Error::read(source, e))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| Error::read(&path, e))?;
        if meta.file_type().is_symlink() {
            return Err(Error::Invalid(format!(
                "preview assets cannot contain symlinks: {}",
                path.display()
            )));
        }
        let target = destination.join(entry.file_name());
        if meta.is_dir() {
            copy_tree(&path, &target)?;
        } else if meta.is_file() {
            match fs::symlink_metadata(&target) {
                Ok(_) => {
                    return Err(Error::Invalid(format!(
                        "preview asset path collides with a generated file: {}",
                        target.display()
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::copy(&path, &target).map_err(|e| Error::write(&target, e))?;
                }
                Err(error) => return Err(Error::read(&target, error)),
            }
        } else {
            return Err(Error::Invalid(format!(
                "unsupported preview asset: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn http_loop(
    server: tiny_http::Server,
    published: Arc<RwLock<Arc<PublishedGeneration>>>,
    control: PreviewControl,
    base_path: String,
) -> Result<(), String> {
    while !control.is_cancelled() {
        let Some(request) = server
            .recv_timeout(Duration::from_millis(100))
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        let snapshot = published
            .read()
            .map_err(|_| "preview publication state poisoned".to_owned())?
            .clone();
        respond(request, &snapshot.root, &base_path)?;
    }
    Ok(())
}

fn respond(request: tiny_http::Request, root: &Path, base_path: &str) -> Result<(), String> {
    let method = request.method().as_str();
    if method != "GET" && method != "HEAD" {
        return request
            .respond(tiny_http::Response::from_string("method not allowed").with_status_code(405))
            .map_err(|e| e.to_string());
    }
    let request_target = request.url();
    let (raw, query) = request_target
        .split_once('?')
        .unwrap_or((request_target, ""));
    if !base_path.is_empty() && raw != base_path && !raw.starts_with(&format!("{base_path}/")) {
        if raw == "/" {
            let location = format!(
                "{base_path}/{}",
                if query.is_empty() {
                    String::new()
                } else {
                    format!("?{query}")
                }
            );
            let response = tiny_http::Response::empty(308).with_header(
                tiny_http::Header::from_bytes("Location", location)
                    .map_err(|_| "invalid redirect header".to_owned())?,
            );
            return request.respond(response).map_err(|e| e.to_string());
        }
        return request
            .respond(tiny_http::Response::from_string("not found").with_status_code(404))
            .map_err(|e| e.to_string());
    }
    if !base_path.is_empty() && raw == base_path {
        let location = format!(
            "{base_path}/{}",
            if query.is_empty() {
                String::new()
            } else {
                format!("?{query}")
            }
        );
        let response = tiny_http::Response::empty(308).with_header(
            tiny_http::Header::from_bytes("Location", location)
                .map_err(|_| "invalid redirect header".to_owned())?,
        );
        return request.respond(response).map_err(|e| e.to_string());
    }
    let site_raw = if base_path.is_empty() {
        raw
    } else {
        raw.strip_prefix(base_path).unwrap_or(raw)
    };
    let site_raw = if site_raw.is_empty() { "/" } else { site_raw };
    let decoded = match percent_encoding::percent_decode_str(site_raw).decode_utf8() {
        Ok(value) => value,
        Err(_) => {
            return request
                .respond(tiny_http::Response::from_string("bad request").with_status_code(400))
                .map_err(|e| e.to_string());
        }
    };
    if decoded.contains(['\\', '\0']) || decoded.chars().any(char::is_control) {
        return request
            .respond(tiny_http::Response::from_string("bad request").with_status_code(400))
            .map_err(|e| e.to_string());
    }
    let relative = decoded.trim_start_matches('/');
    let path = Path::new(relative);
    if path
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return request
            .respond(tiny_http::Response::from_string("bad request").with_status_code(400))
            .map_err(|e| e.to_string());
    }
    let mut target = root.join(path);
    if target.is_dir() && !decoded.ends_with('/') {
        let mut location = raw.to_owned();
        location.push('/');
        if !query.is_empty() {
            location.push('?');
            location.push_str(query);
        }
        let response = tiny_http::Response::empty(308).with_header(
            tiny_http::Header::from_bytes("Location", location)
                .map_err(|_| "invalid redirect header".to_owned())?,
        );
        return request.respond(response).map_err(|e| e.to_string());
    }
    if decoded.ends_with('/') || target.is_dir() {
        target.push("index.html");
    }
    let canonical_root = root.canonicalize().map_err(|e| e.to_string())?;
    let canonical = match target.canonicalize() {
        Ok(path) => path,
        Err(_) => {
            return request
                .respond(tiny_http::Response::from_string("not found").with_status_code(404))
                .map_err(|e| e.to_string());
        }
    };
    if !canonical.starts_with(&canonical_root) {
        return request
            .respond(tiny_http::Response::from_string("not found").with_status_code(404))
            .map_err(|e| e.to_string());
    }
    if !canonical.is_file() {
        return request
            .respond(tiny_http::Response::from_string("not found").with_status_code(404))
            .map_err(|e| e.to_string());
    }
    let mime = mime_guess::from_path(&canonical)
        .first_or_octet_stream()
        .as_ref()
        .to_owned();
    let file = match File::open(&canonical) {
        Ok(file) => file,
        Err(_) => {
            return request
                .respond(tiny_http::Response::from_string("not found").with_status_code(404))
                .map_err(|e| e.to_string());
        }
    };
    let response = tiny_http::Response::from_file(file)
        .with_header(
            tiny_http::Header::from_bytes("Content-Type", mime)
                .map_err(|_| "invalid MIME header".to_owned())?,
        )
        .with_header(
            tiny_http::Header::from_bytes("Cache-Control", "no-store")
                .map_err(|_| "invalid cache header".to_owned())?,
        );
    request.respond(response).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct InputGraph {
    watch_dirs: BTreeMap<PathBuf, DirectoryIdentity>,
    files: BTreeSet<PathBuf>,
    no_follow: BTreeSet<PathBuf>,
    asset_roots: Vec<PathBuf>,
    observation: Observation,
    discovery_errors: BTreeMap<PathBuf, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Observation {
    nodes: BTreeMap<PathBuf, NodeState>,
    discovery_errors: BTreeMap<PathBuf, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NodeState {
    kind: NodeKind,
    canonical: Option<PathBuf>,
    link_target: Option<PathBuf>,
    identity: Option<String>,
    content_sha256: Option<[u8; 32]>,
    readonly: Option<bool>,
    error_kind: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Missing,
    RegularFile,
    Directory,
    Symlink,
    Other,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DirectoryIdentity {
    identity: String,
    canonical: PathBuf,
}

impl InputGraph {
    fn union(&self, other: &Self) -> Self {
        let mut observation = self.observation.clone();
        observation.nodes.extend(other.observation.nodes.clone());
        observation
            .discovery_errors
            .extend(other.observation.discovery_errors.clone());
        let mut discovery_errors = self.discovery_errors.clone();
        discovery_errors.extend(other.discovery_errors.clone());
        let mut asset_roots = self.asset_roots.clone();
        for root in &other.asset_roots {
            if !asset_roots.contains(root) {
                asset_roots.push(root.clone());
            }
        }
        Self {
            watch_dirs: self
                .watch_dirs
                .iter()
                .chain(other.watch_dirs.iter())
                .map(|(path, id)| (path.clone(), id.clone()))
                .collect(),
            files: self.files.union(&other.files).cloned().collect(),
            no_follow: self.no_follow.union(&other.no_follow).cloned().collect(),
            asset_roots,
            observation,
            discovery_errors,
        }
    }
}

fn register_inputs(
    build: &BuildOptions,
    assets: Option<&Path>,
    generation: &GenerationOptions,
) -> Result<InputGraph, Error> {
    let config_path = absolute(&build.config)?;
    let mut paths = vec![config_path.clone()];
    let mut confined_paths = Vec::new();
    if let Ok((config, lexical_root)) = Config::load(&build.config) {
        for input in config
            .contracts
            .iter()
            .map(|item| &item.path)
            .chain(config.pages.iter().map(|item| &item.source))
        {
            paths.push(lexical_root.join(input));
        }
        if let Some(icon) = &config.brand_icon {
            confined_paths.push((lexical_root.clone(), icon.clone()));
        }
        if let Some(pack) = &config.icon_pack {
            for (name, _) in crate::icons::PNG_FILES {
                confined_paths.push((lexical_root.clone(), pack.directory.join(name)));
            }
            confined_paths.push((lexical_root.clone(), pack.directory.join("favicon.ico")));
        }
        for path in config.theme.preview_inputs(&lexical_root) {
            if let Ok(relative) = path.strip_prefix(&lexical_root) {
                confined_paths.push((lexical_root.clone(), relative.to_path_buf()));
            }
        }
    }
    if let Some(showcase) = generation.preview_showcase() {
        paths.extend(crate::showcase::preview_inputs(showcase));
    }

    let mut graph = InputGraph::default();
    for path in paths {
        add_declared_path(&mut graph, &absolute(&path)?)?;
    }
    for (root, relative) in confined_paths {
        add_confined_declared_path(&mut graph, &root, &relative)?;
    }
    if let Some(assets) = assets {
        let root = absolute(assets)?;
        graph.asset_roots.push(root.clone());
        match fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                match output::validate_asset_output_boundary(&build.output, &root) {
                    Ok(()) => collect_asset_tree(&mut graph, &root),
                    Err(error) => {
                        graph
                            .discovery_errors
                            .insert(root.clone(), error.to_string());
                        add_watch_parent(&mut graph, &root);
                    }
                }
            }
            _ => collect_asset_tree(&mut graph, &root),
        }
    }
    graph.observation = observe_graph_with_no_follow(&graph.files, &graph.no_follow);
    graph.observation.discovery_errors = graph.discovery_errors.clone();
    Ok(graph)
}

fn add_declared_path(graph: &mut InputGraph, path: &Path) -> Result<(), Error> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        graph.files.insert(prefix.clone());
        if let Ok(metadata) = fs::symlink_metadata(&prefix)
            && metadata.file_type().is_symlink()
        {
            if let Some(parent) = prefix.parent() {
                add_watch_directory(graph, parent);
            }
            if let Ok(canonical) = prefix.canonicalize() {
                graph.files.insert(canonical.clone());
                add_watch_parent(graph, &canonical);
                graph.files.insert(canonical);
            }
        }
    }
    if let Ok(canonical) = path.canonicalize() {
        graph.files.insert(canonical.clone());
        add_watch_parent(graph, &canonical);
    }
    add_watch_parent(graph, path);
    Ok(())
}

fn add_confined_declared_path(
    graph: &mut InputGraph,
    root: &Path,
    relative: &Path,
) -> Result<(), Error> {
    let mut prefix = absolute(root)?;
    add_watch_directory(graph, &prefix);
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(Error::Invalid(format!(
                "confined preview input must be a relative path without dot segments: {}",
                relative.display()
            )));
        };
        prefix.push(name);
        graph.files.insert(prefix.clone());
        match fs::symlink_metadata(&prefix) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                graph.no_follow.insert(prefix.clone());
                graph.discovery_errors.insert(
                    prefix.clone(),
                    "confined input paths cannot traverse symbolic links".into(),
                );
                if let Some(parent) = prefix.parent() {
                    add_watch_directory(graph, parent);
                }
                return Ok(());
            }
            Ok(metadata) if metadata.is_dir() => add_watch_directory(graph, &prefix),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                add_watch_parent(graph, &prefix);
                return Ok(());
            }
            Err(error) => {
                graph
                    .discovery_errors
                    .insert(prefix.clone(), error.kind().to_string());
                add_watch_parent(graph, &prefix);
                return Ok(());
            }
        }
    }
    add_watch_parent(graph, &prefix);
    Ok(())
}

fn add_watch_parent(graph: &mut InputGraph, path: &Path) {
    let mut candidate = path.to_path_buf();
    loop {
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.is_dir() => {
                add_watch_directory(graph, &candidate);
                return;
            }
            Ok(metadata)
                if metadata.file_type().is_symlink()
                    && fs::metadata(&candidate).is_ok_and(|target| target.is_dir()) =>
            {
                add_watch_directory(graph, &candidate);
                return;
            }
            Ok(_) => {}
            Err(_) => {}
        }
        if !candidate.pop() {
            return;
        }
    }
}

fn add_watch_directory(graph: &mut InputGraph, path: &Path) {
    let Ok(canonical) = path.canonicalize() else {
        return;
    };
    let Ok(metadata) = fs::metadata(&canonical) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    graph.watch_dirs.insert(
        canonical.clone(),
        DirectoryIdentity {
            identity: metadata_identity(&metadata),
            canonical,
        },
    );
}

fn collect_asset_tree(graph: &mut InputGraph, root: &Path) {
    graph.files.insert(root.to_path_buf());
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) => {
            graph
                .discovery_errors
                .insert(root.to_path_buf(), error.kind().to_string());
            add_watch_parent(graph, root);
            return;
        }
    };
    if metadata.file_type().is_symlink() {
        graph.no_follow.insert(root.to_path_buf());
        graph
            .discovery_errors
            .insert(root.to_path_buf(), "asset root is a symlink".into());
        add_watch_parent(graph, root);
        return;
    }
    if !metadata.is_dir() {
        graph
            .discovery_errors
            .insert(root.to_path_buf(), "asset root is not a directory".into());
        add_watch_parent(graph, root);
        return;
    }
    add_watch_directory(graph, root);
    collect_asset_directory(graph, root);
}

fn collect_asset_directory(graph: &mut InputGraph, directory: &Path) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            graph
                .discovery_errors
                .insert(directory.to_path_buf(), error.kind().to_string());
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                graph
                    .discovery_errors
                    .insert(directory.to_path_buf(), error.kind().to_string());
                continue;
            }
        };
        let path = entry.path();
        graph.files.insert(path.clone());
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                graph
                    .discovery_errors
                    .insert(path, error.kind().to_string());
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            graph.no_follow.insert(path.clone());
            graph
                .discovery_errors
                .insert(path, "asset symlinks are not allowed".into());
        } else if metadata.is_dir() {
            add_watch_directory(graph, &path);
            collect_asset_directory(graph, &path);
        } else if !metadata.is_file() {
            graph.discovery_errors.insert(
                path,
                "asset entry is not a regular file or directory".into(),
            );
        }
    }
}

#[cfg(test)]
fn observe_graph(files: &BTreeSet<PathBuf>) -> Observation {
    observe_graph_with_no_follow(files, &BTreeSet::new())
}

fn observe_graph_with_no_follow(
    files: &BTreeSet<PathBuf>,
    no_follow: &BTreeSet<PathBuf>,
) -> Observation {
    use std::collections::BTreeMap as Cache;
    let mut cache: Cache<PathBuf, Result<[u8; 32], String>> = Cache::new();
    let nodes = files
        .iter()
        .map(|path| {
            let state = if no_follow.contains(path) {
                observe_node_without_following(path, &mut cache)
            } else {
                observe_node(path, &mut cache)
            };
            (path.clone(), state)
        })
        .collect();
    Observation {
        nodes,
        discovery_errors: BTreeMap::new(),
    }
}

fn observe_node_without_following(
    path: &Path,
    cache: &mut BTreeMap<PathBuf, Result<[u8; 32], String>>,
) -> NodeState {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return missing_node(),
        Err(error) => return unreadable_node(error.kind().to_string()),
    };
    if !metadata.file_type().is_symlink() {
        return observe_node(path, cache);
    }
    NodeState {
        kind: NodeKind::Symlink,
        canonical: None,
        link_target: fs::read_link(path).ok(),
        identity: Some(metadata_identity(&metadata)),
        content_sha256: None,
        readonly: Some(metadata.permissions().readonly()),
        error_kind: Some("ForbiddenSymlink".into()),
    }
}

fn observe_node(path: &Path, cache: &mut BTreeMap<PathBuf, Result<[u8; 32], String>>) -> NodeState {
    let link_meta = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return missing_node(),
        Err(error) => return unreadable_node(error.kind().to_string()),
    };
    let is_link = link_meta.file_type().is_symlink();
    let link_target = is_link.then(|| fs::read_link(path).ok()).flatten();
    let canonical = path.canonicalize().ok();
    let target_meta = if is_link {
        fs::metadata(path).ok()
    } else {
        Some(link_meta.clone())
    };
    let Some(metadata) = target_meta else {
        return NodeState {
            kind: NodeKind::Symlink,
            canonical,
            link_target,
            identity: Some(metadata_identity(&link_meta)),
            content_sha256: None,
            readonly: Some(link_meta.permissions().readonly()),
            error_kind: Some("NotFound".into()),
        };
    };
    let kind = if is_link {
        NodeKind::Symlink
    } else if metadata.is_file() {
        NodeKind::RegularFile
    } else if metadata.is_dir() {
        NodeKind::Directory
    } else {
        NodeKind::Other
    };
    let mut content_sha256 = None;
    let mut error_kind = None;
    if metadata.is_file()
        && let Some(referent) = canonical.as_ref()
    {
        let fingerprint = cache
            .entry(referent.clone())
            .or_insert_with(|| hash_file(referent));
        match fingerprint {
            Ok(hash) => content_sha256 = Some(*hash),
            Err(kind) => error_kind = Some(kind.clone()),
        }
    }
    NodeState {
        kind,
        canonical,
        link_target,
        identity: Some(if is_link {
            format!(
                "link:{};target:{}",
                metadata_identity(&link_meta),
                metadata_identity(&metadata)
            )
        } else {
            metadata_identity(&metadata)
        }),
        content_sha256,
        readonly: Some(metadata.permissions().readonly()),
        error_kind,
    }
}

fn missing_node() -> NodeState {
    NodeState {
        kind: NodeKind::Missing,
        canonical: None,
        link_target: None,
        identity: None,
        content_sha256: None,
        readonly: None,
        error_kind: None,
    }
}

fn unreadable_node(kind: String) -> NodeState {
    NodeState {
        kind: NodeKind::Unreadable,
        canonical: None,
        link_target: None,
        identity: None,
        content_sha256: None,
        readonly: None,
        error_kind: Some(kind),
    }
}

fn hash_file(path: &Path) -> Result<[u8; 32], String> {
    use std::io::Read;
    let mut file = File::open(path).map_err(|error| error.kind().to_string())?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| error.kind().to_string())?;
        if count == 0 {
            break;
        }
        sha2::Digest::update(&mut hasher, &buffer[..count]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(unix)]
fn metadata_identity(metadata: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}:{}:{}", metadata.dev(), metadata.ino(), metadata.mode())
}

#[cfg(not(unix))]
fn metadata_identity(metadata: &fs::Metadata) -> String {
    format!(
        "{:?}:{:?}:{}:{}",
        metadata.created().ok(),
        metadata.modified().ok(),
        metadata.len(),
        metadata.permissions().readonly()
    )
}

fn apply_watches(
    watcher: &mut RecommendedWatcher,
    next: &BTreeMap<PathBuf, DirectoryIdentity>,
    prior: &BTreeMap<PathBuf, DirectoryIdentity>,
) -> Result<BTreeMap<PathBuf, DirectoryIdentity>, Error> {
    let mut registered = prior.clone();
    for (path, identity) in prior {
        if next.get(path) != Some(identity) {
            match watcher.unwatch(path) {
                Ok(()) => {}
                Err(error) if matches!(error.kind, notify::ErrorKind::WatchNotFound) => {}
                Err(error) => return Err(native_watch_error("retire", path, error)),
            }
            registered.remove(path);
        }
    }
    for (path, identity) in next {
        if registered.get(path) == Some(identity) {
            continue;
        }
        if !fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
        match watcher.watch(path, RecursiveMode::NonRecursive) {
            Ok(()) => {
                registered.insert(path.clone(), identity.clone());
            }
            Err(error) if expected_watch_race(&error) => {}
            Err(error) => return Err(native_watch_error("watch", path, error)),
        }
    }
    Ok(registered)
}

fn expected_watch_race(error: &notify::Error) -> bool {
    matches!(
        error.kind,
        notify::ErrorKind::WatchNotFound | notify::ErrorKind::PathNotFound
    ) || matches!(&error.kind, notify::ErrorKind::Io(io_error) if matches!(io_error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory))
}

fn native_watch_error(action: &str, path: &Path, error: notify::Error) -> Error {
    Error::Invalid(format!(
        "failed to {action} preview input watch {}: {:?} (paths: {:?})",
        path.display(),
        error.kind,
        error.paths
    ))
}

fn hint_is_relevant(paths: &[PathBuf], graph: &InputGraph) -> bool {
    paths.iter().any(|path| {
        path.as_os_str().is_empty()
            || graph.files.contains(path)
            || graph.asset_roots.iter().any(|root| path.starts_with(root))
            || graph
                .watch_dirs
                .keys()
                .any(|directory| path.starts_with(directory))
    })
}

fn event_is_relevant(event: &notify::Event, graph: &InputGraph) -> bool {
    event_kind_is_relevant(&event.kind) && hint_is_relevant(&event.paths, graph)
}

fn event_kind_is_relevant(kind: &notify::EventKind) -> bool {
    !matches!(
        kind,
        notify::EventKind::Access(_)
            | notify::EventKind::Modify(notify::event::ModifyKind::Metadata(_))
    )
}

fn absolute(path: &Path) -> Result<PathBuf, Error> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| Error::Invalid(format!("failed to resolve current directory: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        add_confined_declared_path, copy_assets, event_kind_is_relevant, observe_graph,
        observe_graph_with_no_follow, output,
    };
    use std::collections::BTreeSet;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn watcher_drops_access_and_metadata_kinds_before_queueing() {
        assert!(!event_kind_is_relevant(&notify::EventKind::Access(
            notify::event::AccessKind::Read
        )));
        assert!(!event_kind_is_relevant(&notify::EventKind::Modify(
            notify::event::ModifyKind::Metadata(notify::event::MetadataKind::Any)
        )));
        assert!(event_kind_is_relevant(&notify::EventKind::Modify(
            notify::event::ModifyKind::Data(notify::event::DataChange::Any)
        )));
        assert!(event_kind_is_relevant(&notify::EventKind::Create(
            notify::event::CreateKind::File
        )));
    }

    #[test]
    fn copy_assets_merges_shared_directories_and_rejects_file_collisions_before_copy() {
        let temp = TempDir::new().expect("asset merge fixture");
        let source = temp.path().join("author-assets");
        let served = temp.path().join("served");
        let output = temp.path().join("preview-output");
        fs::create_dir_all(source.join("shared")).expect("create source tree");
        fs::create_dir_all(served.join("assets/shared")).expect("create generated tree");
        fs::create_dir_all(&output).expect("create output root");
        fs::write(source.join("attachment.csv"), b"new attachment")
            .expect("write staged attachment");
        fs::write(source.join("shared/new.txt"), b"new file").expect("write staged child");
        fs::write(served.join("assets/shared/theme.css"), b"generated theme")
            .expect("write generated child");
        copy_assets(&source, &served, &output).expect("merge distinct files");
        assert_eq!(
            fs::read(served.join("assets/attachment.csv")).expect("read staged attachment"),
            b"new attachment"
        );
        assert_eq!(
            fs::read(served.join("assets/shared/theme.css")).expect("read generated file"),
            b"generated theme"
        );

        fs::remove_file(served.join("assets/attachment.csv")).expect("reset staged root file");
        fs::remove_file(served.join("assets/shared/new.txt")).expect("reset staged child");
        fs::write(source.join("shared/theme.css"), b"must not overwrite")
            .expect("write colliding staged file");
        let error = copy_assets(&source, &served, &output).expect_err("file collision fails");
        assert!(error.to_string().contains("collides"));
        assert!(!served.join("assets/shared/new.txt").exists());
        assert_eq!(
            fs::read(served.join("assets/shared/theme.css")).expect("generated file survives"),
            b"generated theme"
        );
    }

    #[test]
    fn copy_assets_rejects_ascii_case_folded_collisions() {
        let temp = TempDir::new().expect("asset case fixture");
        let source = temp.path().join("author-assets");
        let served = temp.path().join("served");
        let output = temp.path().join("preview-output");
        fs::create_dir_all(&source).expect("create source tree");
        fs::create_dir_all(served.join("assets")).expect("create generated tree");
        fs::create_dir_all(&output).expect("create output root");
        fs::write(source.join("Logo.svg"), b"staged").expect("write staged file");
        fs::write(served.join("assets/logo.svg"), b"generated").expect("write generated file");
        let error = copy_assets(&source, &served, &output).expect_err("case collision fails");
        assert!(error.to_string().contains("collides"));
        assert_eq!(
            fs::read(served.join("assets/logo.svg")).expect("read generated file"),
            b"generated"
        );
    }

    #[test]
    fn observations_detect_same_length_content_changes_with_restored_mtime() {
        use std::fs::File;

        let temp = TempDir::new().expect("observation fixture");
        let file = temp.path().join("page.md");
        fs::write(&file, b"alpha").expect("write first contents");
        let original_time = fs::metadata(&file)
            .expect("read initial metadata")
            .modified()
            .expect("read initial modification time");
        let files = BTreeSet::from([file.clone()]);
        let before = observe_graph(&files)
            .nodes
            .remove(&file)
            .expect("observe file");

        fs::write(&file, b"bravo").expect("write same-length changed contents");
        File::options()
            .write(true)
            .open(&file)
            .expect("open changed file")
            .set_times(std::fs::FileTimes::new().set_modified(original_time))
            .expect("restore original modification time");
        assert_eq!(
            fs::metadata(&file)
                .expect("read changed metadata")
                .modified()
                .unwrap(),
            original_time
        );
        let after = observe_graph(&files)
            .nodes
            .remove(&file)
            .expect("observe changed file");
        assert_eq!(before.identity, after.identity, "inode and mode are stable");
        assert_ne!(before.content_sha256, after.content_sha256);
    }

    #[cfg(unix)]
    #[test]
    fn observations_detect_symlink_retargeting() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("symlink observation fixture");
        let first = temp.path().join("first.md");
        let second = temp.path().join("second.md");
        let link = temp.path().join("current.md");
        fs::write(&first, b"first target").expect("write first target");
        fs::write(&second, b"other target").expect("write second target");
        symlink(&first, &link).expect("link first target");
        let files = BTreeSet::from([link.clone()]);
        let before = observe_graph(&files)
            .nodes
            .remove(&link)
            .expect("observe link");
        fs::remove_file(&link).expect("remove old link");
        symlink(&second, &link).expect("link second target");
        let after = observe_graph(&files)
            .nodes
            .remove(&link)
            .expect("observe retargeted link");
        assert_ne!(before.canonical, after.canonical);
        assert_ne!(before.content_sha256, after.content_sha256);
    }

    #[cfg(unix)]
    #[test]
    fn forbidden_asset_symlink_observation_never_reads_its_referent() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("asset symlink observation fixture");
        let outside = temp.path().join("outside.csv");
        let link = temp.path().join("escape.csv");
        fs::write(&outside, b"outside version one").expect("write outside target");
        symlink(&outside, &link).expect("create forbidden asset symlink");
        let files = BTreeSet::from([link.clone()]);
        let no_follow = BTreeSet::from([link.clone()]);
        let before = observe_graph_with_no_follow(&files, &no_follow)
            .nodes
            .remove(&link)
            .expect("observe link metadata");
        fs::write(&outside, b"outside version two with new bytes")
            .expect("change outside referent");
        let after = observe_graph_with_no_follow(&files, &no_follow)
            .nodes
            .remove(&link)
            .expect("reobserve link metadata");
        assert_eq!(
            before, after,
            "forbidden link observation does not traverse target"
        );
        assert_eq!(after.kind, super::NodeKind::Symlink);
        assert_eq!(after.canonical, None);
        assert_eq!(after.content_sha256, None);
    }

    #[cfg(unix)]
    #[test]
    fn confined_theme_path_stops_at_symlink_and_keeps_only_recovery_watch() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("confined path fixture");
        let root = temp.path().join("project");
        let outside = temp.path().join("outside");
        fs::create_dir_all(root.join("themes")).expect("create project theme root");
        fs::create_dir(&outside).expect("create outside target");
        let outside_file = outside.join("styles.css");
        fs::write(&outside_file, b"private stylesheet").expect("write outside target");
        symlink(&outside, root.join("themes/live")).expect("insert forbidden theme directory link");

        let mut graph = super::InputGraph::default();
        add_confined_declared_path(
            &mut graph,
            &root,
            std::path::Path::new("themes/live/styles.css"),
        )
        .expect("discover confined theme path");
        let link = root.join("themes/live");
        assert!(graph.files.contains(&link));
        assert!(graph.no_follow.contains(&link));
        assert!(!graph.files.contains(&outside_file));
        let observed = observe_graph_with_no_follow(&graph.files, &graph.no_follow);
        let symlink_state = observed.nodes.get(&link).expect("observe the link itself");
        assert_eq!(symlink_state.kind, super::NodeKind::Symlink);
        assert_eq!(symlink_state.canonical, None);
        assert_eq!(symlink_state.content_sha256, None);
        assert!(
            graph
                .watch_dirs
                .contains_key(&root.join("themes").canonicalize().unwrap())
        );
        assert_eq!(
            fs::read(&outside_file).expect("outside target remains unchanged"),
            b"private stylesheet"
        );
    }

    #[test]
    fn built_in_theme_preview_inputs_are_compiled_and_have_no_filesystem_paths() {
        let root = TempDir::new().expect("theme preview input fixture");
        let selection: crate::theme::ThemeSelection =
            serde_json::from_str(r#"{"source":{"builtin":"neutral-example"}}"#)
                .expect("parse built-in theme selection");
        assert!(selection.preview_inputs(root.path()).is_empty());

        let catalog: crate::theme::ThemeSelection = serde_json::from_str(
            r#"{"catalog":[{"builtin":"fumadocs"},{"builtin":"neutral-example"}]}"#,
        )
        .expect("parse built-in theme catalog");
        assert!(catalog.preview_inputs(root.path()).is_empty());
    }

    #[test]
    fn invalid_custom_theme_manifest_does_not_declare_escaped_children() {
        let root = TempDir::new().expect("theme manifest fixture");
        let themes = root.path().join("themes");
        std::fs::create_dir(&themes).expect("create theme root");
        let manifest_path = themes.join("theme.json");
        std::fs::write(
            &manifest_path,
            br#"{"version":1,"id":"unsafe-theme","extends":"fumadocs","stylesheet":"../outside.css"}"#,
        )
        .expect("write invalid theme manifest");
        let selection: crate::theme::ThemeSelection = serde_json::from_value(serde_json::json!({
            "source": {"file": "themes/theme.json"}
        }))
        .expect("parse theme selection");
        assert_eq!(
            selection.preview_inputs(root.path()),
            vec![manifest_path],
            "invalid typed manifest retains only itself for repair"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prospective_output_under_asset_symlink_is_rejected_before_creation() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("asset boundary fixture");
        let assets = temp.path().join("assets");
        let alias = temp.path().join("asset-alias");
        fs::create_dir(&assets).expect("create asset tree");
        symlink(&assets, &alias).expect("create parent alias into assets");
        let requested = alias.join("new-parent/preview-output");
        let resolved = output::resolve_prospective(&requested).expect("resolve physical parent");
        assert!(resolved.starts_with(assets.canonicalize().unwrap()));
        let error = output::validate_asset_output_boundary(&requested, &assets)
            .expect_err("overlapping output is refused");
        assert!(error.to_string().contains("overlap"));
        assert!(!assets.join("new-parent").exists());
    }
}
