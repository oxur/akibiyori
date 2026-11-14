//! Local, single-project live preview built on the real site pipeline.

use std::fs::{self, File, OpenOptions};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::config::Config;
use crate::{BuildOptions, Error, GenerationOptions, build_with_options};

const OWNER_FILE: &str = ".akibiyori-preview-owner.json";
const LOCK_FILE: &str = ".akibiyori-preview.lock";
const GENERATION_MARKER: &str = ".akibiyori-generation";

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

    /// Copy this directory's files into the public `assets/` tree after each build.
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
    let root = absolute(&options.build.output)?;
    check_preview_root(&root)?;
    validate_boundaries(options, &root)?;
    fs::create_dir_all(&root).map_err(|e| Error::write(&root, e))?;
    ensure_owned_contents(&root)?;
    let state_dir = root.join(".akibiyori-preview-state");
    if let Ok(metadata) = fs::symlink_metadata(&state_dir)
        && (metadata.file_type().is_symlink() || !metadata.is_dir())
    {
        return Err(Error::Invalid(
            "preview state path must be a real directory".into(),
        ));
    }
    fs::create_dir_all(&state_dir).map_err(|e| Error::write(&state_dir, e))?;
    let lock_path = state_dir.join(LOCK_FILE);
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| Error::write(&lock_path, e))?;
    lock.try_lock()
        .map_err(|e| Error::Invalid(format!("preview output is already in use: {e}")))?;
    let owner = owner_identity(&options.build)?;
    let owner_path = state_dir.join(OWNER_FILE);
    match fs::read(&owner_path) {
        Ok(existing) if existing != owner => {
            return Err(Error::Invalid(format!(
                "preview output {} is owned by a different config input root or base path",
                root.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::write(&owner_path, &owner).map_err(|e| Error::write(&owner_path, e))?
        }
        Err(e) => return Err(Error::read(&owner_path, e)),
    }
    validate_state_contents(&state_dir)?;

    let (event_tx, event_rx) = mpsc::sync_channel(256);
    let dirty_overflow = Arc::new(AtomicBool::new(false));
    let watcher_error = Arc::new(Mutex::new(None::<String>));
    let mut watched = InputGraph::default();
    let mut watcher = if options.watch {
        let callback_tx = event_tx.clone();
        let callback_overflow = dirty_overflow.clone();
        let callback_error = watcher_error.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| match event {
                Ok(event) => {
                    if callback_tx
                        .try_send(WatchMessage::Paths(event.paths))
                        .is_err()
                    {
                        callback_overflow.store(true, Ordering::Release);
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    if callback_tx
                        .try_send(WatchMessage::Error(message.clone()))
                        .is_err()
                        && let Ok(mut slot) = callback_error.lock()
                    {
                        *slot = Some(message);
                    }
                }
            },
            notify::Config::default(),
        )
        .map_err(|e| Error::Invalid(format!("failed to create input watcher: {e}")))?;
        watched = register_inputs(
            &options.build,
            options.assets.as_deref(),
            &options.generation,
        )?;
        apply_watches(
            &mut watcher,
            &watched.watch_dirs,
            &std::collections::BTreeSet::new(),
        )?;
        Some(watcher)
    } else {
        None
    };

    if control.is_cancelled() {
        return Ok(());
    }
    let mut generation_num = 0_u64;
    let mut last_good_graph = watched.clone();
    let listener = TcpListener::bind(options.address).map_err(|e| {
        Error::Invalid(format!(
            "failed to bind preview address {}: {e}",
            options.address
        ))
    })?;
    let address = listener
        .local_addr()
        .map_err(|e| Error::Invalid(format!("failed to read preview listener address: {e}")))?;
    let (first_id, first_result) = build_generation(options, &root, generation_num);
    let first = match first_result {
        Ok(generation) => generation,
        Err(error) => {
            prune_generations(&root, &[], &[first_id], &[]);
            return Err(error);
        }
    };
    if options.watch {
        let after_initial_graph = register_inputs(
            &options.build,
            options.assets.as_deref(),
            &options.generation,
        )?;
        if watched.snapshots != after_initial_graph.snapshots {
            dirty_overflow.store(true, Ordering::Release);
        }
        if let Some(watcher) = watcher.as_mut() {
            apply_watches(
                watcher,
                &after_initial_graph.watch_dirs,
                &watched.watch_dirs,
            )?;
        }
        watched = after_initial_graph;
        last_good_graph = watched.clone();
    }
    if let Ok(mut slot) = watcher_error.lock()
        && let Some(error) = slot.take()
    {
        return Err(Error::Invalid(format!(
            "preview input watcher failed before initial build completed: {error}"
        )));
    }
    if control.is_cancelled() {
        return Ok(());
    }
    let published = Arc::new(RwLock::new(Arc::new(first)));
    let first_site_root = published
        .read()
        .map_err(|_| Error::Invalid("preview publication state was poisoned".into()))?
        .root
        .clone();
    let mut current_id = first_id;
    let mut previous_id: Option<String> = None;
    let mut latest_failed: Option<String> = None;
    // Keep the latest declaration snapshot separate from `watched`, which can
    // include last-good inputs needed to recover from an invalid attempt.
    let mut observed_graph = watched.clone();
    let initial_snapshot = published
        .read()
        .map_err(|_| Error::Invalid("preview publication state was poisoned".into()))?
        .clone();
    let mut generations = vec![Arc::downgrade(&initial_snapshot)];
    drop(initial_snapshot);
    let http_published = published.clone();
    let http_cancel = control.clone();
    let (http_error_tx, http_error_rx) = mpsc::channel();
    let http_base = options.build.base_path.clone();
    let http_thread = thread::Builder::new()
        .name("akibiyori-preview-http".into())
        .spawn(move || {
            if let Err(error) = http_loop(listener, http_published, http_cancel, http_base) {
                let _ = http_error_tx.send(error);
            }
        })
        .map_err(|e| Error::Invalid(format!("failed to start preview HTTP worker: {e}")))?;
    let root_url = public_url(address, &options.build.base_path, &options.build.config);
    on_event(PreviewEvent::Ready {
        url: root_url,
        address,
        site_root: first_site_root,
    });

    while !control.is_cancelled() {
        if let Ok(error) = http_error_rx.try_recv() {
            control.cancel();
            let _ = http_thread.join();
            return Err(Error::Invalid(format!(
                "preview HTTP worker failed: {error}"
            )));
        }
        if let Ok(mut slot) = watcher_error.lock()
            && let Some(error) = slot.take()
        {
            control.cancel();
            let _ = http_thread.join();
            return Err(Error::Invalid(format!(
                "preview input watcher failed: {error}"
            )));
        }
        let next_message = if dirty_overflow.swap(false, Ordering::AcqRel) {
            Some(WatchMessage::Paths(vec![PathBuf::new()]))
        } else {
            match event_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(message) => Some(message),
                Err(mpsc::RecvTimeoutError::Timeout) if options.watch => {
                    // Native watcher callbacks are the fast path. Periodically
                    // compare the finite, typed input graph as a conservative
                    // recovery path for dropped/coalesced platform events and
                    // newly added files below an explicitly selected assets
                    // directory.
                    let current = register_inputs(
                        &options.build,
                        options.assets.as_deref(),
                        &options.generation,
                    )?;
                    if current.files != observed_graph.files
                        || current.snapshots != observed_graph.snapshots
                    {
                        Some(WatchMessage::Paths(vec![PathBuf::new()]))
                    } else {
                        None
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        match next_message {
            Some(WatchMessage::Error(error)) => {
                control.cancel();
                let _ = http_thread.join();
                return Err(Error::Invalid(format!(
                    "preview input watcher failed: {error}"
                )));
            }
            Some(WatchMessage::Paths(paths)) => {
                if !is_relevant(&paths, &root, &watched) {
                    continue;
                }
                loop {
                    match event_rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(WatchMessage::Paths(_)) => continue,
                        Ok(WatchMessage::Error(error)) => {
                            if let Ok(mut slot) = watcher_error.lock() {
                                *slot = Some(error);
                            }
                        }
                        Err(
                            mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected,
                        ) => break,
                    }
                }
                if control.is_cancelled() {
                    break;
                }
                generation_num += 1;
                let attempt_graph = register_inputs(
                    &options.build,
                    options.assets.as_deref(),
                    &options.generation,
                )?;
                let recovery_graph = last_good_graph.union(&attempt_graph);
                if let Some(watcher) = watcher.as_mut() {
                    apply_watches(watcher, &recovery_graph.watch_dirs, &watched.watch_dirs)?;
                }
                watched = recovery_graph;
                observed_graph = attempt_graph.clone();
                let (attempt_id, result) = build_generation(options, &root, generation_num);
                let after_build_graph = register_inputs(
                    &options.build,
                    options.assets.as_deref(),
                    &options.generation,
                )?;
                if attempt_graph.snapshots != after_build_graph.snapshots {
                    dirty_overflow.store(true, Ordering::Release);
                }
                let build_succeeded = result.is_ok();
                match result {
                    Ok(next) => {
                        let site_root = next.root.clone();
                        let next_arc = Arc::new(next);
                        let old = {
                            let mut state = published.write().map_err(|_| {
                                Error::Invalid("preview publication state was poisoned".into())
                            })?;
                            std::mem::replace(&mut *state, next_arc.clone())
                        };
                        generations.push(Arc::downgrade(&old));
                        previous_id = Some(std::mem::replace(&mut current_id, attempt_id));
                        last_good_graph = attempt_graph.clone();
                        on_event(PreviewEvent::Rebuilt { site_root });
                        prune_generations(
                            &root,
                            &[current_id.clone()]
                                .into_iter()
                                .chain(previous_id.clone())
                                .collect::<Vec<_>>(),
                            latest_failed.iter().cloned().collect::<Vec<_>>().as_slice(),
                            &generations,
                        );
                        generations.retain(|generation| generation.strong_count() > 0);
                    }
                    Err(error) => {
                        latest_failed = Some(attempt_id);
                        on_event(PreviewEvent::BuildFailed {
                            message: error.to_string(),
                        });
                        prune_generations(
                            &root,
                            &[current_id.clone()]
                                .into_iter()
                                .chain(previous_id.clone())
                                .collect::<Vec<_>>(),
                            latest_failed.iter().cloned().collect::<Vec<_>>().as_slice(),
                            &generations,
                        );
                    }
                }
                if build_succeeded {
                    if let Some(watcher) = watcher.as_mut() {
                        apply_watches(watcher, &attempt_graph.watch_dirs, &watched.watch_dirs)?;
                    }
                    watched = attempt_graph;
                }
            }
            None => {}
        }
    }
    drop(watcher.take());
    control.cancel();
    http_thread
        .join()
        .map_err(|_| Error::Invalid("preview HTTP worker panicked".into()))?;
    drop(lock);
    Ok(())
}

#[derive(Debug)]
enum WatchMessage {
    Paths(Vec<PathBuf>),
    Error(String),
}

fn build_generation(
    options: &ServeOptions,
    root: &Path,
    number: u64,
) -> (String, Result<PublishedGeneration, Error>) {
    let id = format!(
        "{}-{number}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let gen_root = root
        .join(".akibiyori-preview-state")
        .join("generations")
        .join(&id);
    let result = (|| {
        fs::create_dir_all(&gen_root).map_err(|e| Error::write(&gen_root, e))?;
        fs::write(
            gen_root.join(GENERATION_MARKER),
            b"akibiyori-preview-generation-v1\n",
        )
        .map_err(|e| Error::write(&gen_root, e))?;
        let mut build = options.build.clone();
        build.output = gen_root.join("build");
        let report = build_with_options(&build, &options.generation)?;
        if let Some(assets) = &options.assets {
            copy_assets(assets, &report.served_dir)?;
        }
        Ok(PublishedGeneration {
            root: report.served_dir,
            id: id.clone(),
        })
    })();
    (id, result)
}

fn copy_assets(source: &Path, served: &Path) -> Result<(), Error> {
    let meta = fs::symlink_metadata(source).map_err(|e| Error::read(source, e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::Invalid(
            "preview assets must be a real directory".into(),
        ));
    }
    let destination = served.join("assets");
    if destination.exists() {
        return Err(Error::Invalid(
            "preview assets collide with generated assets".into(),
        ));
    }
    copy_tree(source, &destination)
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), Error> {
    fs::create_dir_all(destination).map_err(|e| Error::write(destination, e))?;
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
            fs::copy(&path, &target).map_err(|e| Error::write(&target, e))?;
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
    listener: TcpListener,
    published: Arc<RwLock<Arc<PublishedGeneration>>>,
    control: PreviewControl,
    base_path: String,
) -> Result<(), String> {
    let server = tiny_http::Server::from_listener(listener, None).map_err(|e| e.to_string())?;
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

#[derive(Debug, Clone, Default)]
struct InputGraph {
    watch_dirs: std::collections::BTreeSet<PathBuf>,
    files: std::collections::BTreeSet<PathBuf>,
    asset_roots: Vec<PathBuf>,
    snapshots: std::collections::BTreeMap<PathBuf, Option<FileStamp>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    length: u64,
    modified: Option<SystemTime>,
}

impl InputGraph {
    fn union(&self, other: &Self) -> Self {
        Self {
            watch_dirs: self.watch_dirs.union(&other.watch_dirs).cloned().collect(),
            files: self.files.union(&other.files).cloned().collect(),
            asset_roots: self
                .asset_roots
                .iter()
                .chain(&other.asset_roots)
                .cloned()
                .collect(),
            snapshots: self
                .snapshots
                .iter()
                .chain(&other.snapshots)
                .map(|(path, stamp)| (path.clone(), stamp.clone()))
                .collect(),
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
            paths.push(lexical_root.join(icon));
        }
        if let Some(pack) = &config.icon_pack {
            for (name, _) in crate::icons::PNG_FILES {
                paths.push(lexical_root.join(&pack.directory).join(name));
            }
            paths.push(lexical_root.join(&pack.directory).join("favicon.ico"));
        }
        paths.extend(config.theme.preview_inputs(&lexical_root));
    }
    if let Some(showcase) = generation.preview_showcase() {
        paths.extend(crate::showcase::preview_inputs(showcase));
    }
    let mut asset_dirs = Vec::new();
    if let Some(assets) = assets {
        let assets = absolute(assets)?;
        collect_asset_directories(&assets, &mut asset_dirs, &mut paths)?;
    }
    let mut graph = InputGraph::default();
    for path in paths {
        let mut prefix = PathBuf::new();
        for component in path.components() {
            prefix.push(component.as_os_str());
            if fs::symlink_metadata(&prefix).is_ok_and(|metadata| metadata.file_type().is_symlink())
                && let Some(parent) = prefix.parent()
            {
                graph.watch_dirs.insert(parent.to_path_buf());
            }
        }
        let mut candidates = vec![path.clone()];
        if let Ok(canonical) = path.canonicalize() {
            candidates.push(canonical);
        }
        for candidate in candidates {
            graph.files.insert(candidate.clone());
            let mut parent_path = candidate;
            while !parent_path.exists() {
                if !parent_path.pop() {
                    break;
                }
            }
            if parent_path.is_dir() {
                graph.watch_dirs.insert(parent_path);
            } else if let Some(parent) = parent_path.parent() {
                graph.watch_dirs.insert(parent.to_path_buf());
            }
        }
    }
    for directory in asset_dirs {
        graph.watch_dirs.insert(directory);
    }
    if let Some(assets) = assets {
        graph.asset_roots.push(absolute(assets)?);
    }
    graph.snapshots = graph
        .files
        .iter()
        .map(|path| (path.clone(), file_stamp(path)))
        .collect();
    Ok(graph)
}

fn collect_asset_directories(
    root: &Path,
    directories: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
) -> Result<(), Error> {
    let metadata = fs::symlink_metadata(root).map_err(|e| Error::read(root, e))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::Invalid(
            "preview assets must be a real directory".into(),
        ));
    }
    directories.push(root.to_path_buf());
    for entry in fs::read_dir(root).map_err(|e| Error::read(root, e))? {
        let entry = entry.map_err(|e| Error::read(root, e))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|e| Error::read(&path, e))?;
        if metadata.file_type().is_symlink() {
            return Err(Error::Invalid(format!(
                "preview assets cannot contain symlinks: {}",
                path.display()
            )));
        }
        if metadata.is_dir() {
            collect_asset_directories(&path, directories, files)?;
        } else if metadata.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

fn apply_watches(
    watcher: &mut RecommendedWatcher,
    next: &std::collections::BTreeSet<PathBuf>,
    prior: &std::collections::BTreeSet<PathBuf>,
) -> Result<(), Error> {
    for path in prior.difference(next) {
        watcher.unwatch(path).map_err(|e| {
            Error::Invalid(format!("failed to retire watch {}: {e}", path.display()))
        })?;
    }
    for path in next.difference(prior) {
        watcher
            .watch(path, RecursiveMode::NonRecursive)
            .map_err(|e| Error::Invalid(format!("failed to watch {}: {e}", path.display())))?;
    }
    Ok(())
}

fn is_relevant(paths: &[PathBuf], root: &Path, graph: &InputGraph) -> bool {
    paths.iter().any(|path| {
        if path.as_os_str().is_empty() {
            return true;
        }
        if path.starts_with(root) || path.components().any(|part| part.as_os_str() == ".git") {
            return false;
        }
        if graph.files.contains(path) {
            return graph
                .snapshots
                .get(path)
                .is_none_or(|previous| file_stamp(path) != *previous);
        }
        if graph
            .asset_roots
            .iter()
            .any(|asset| path.starts_with(asset))
        {
            return if path.is_file() {
                graph
                    .snapshots
                    .get(path)
                    .is_none_or(|previous| file_stamp(path) != *previous)
            } else {
                graph.snapshots.iter().any(|(input, previous)| {
                    input.starts_with(path) && file_stamp(input) != *previous
                })
            };
        }
        graph.watch_dirs.contains(path)
            && graph
                .snapshots
                .iter()
                .any(|(input, previous)| file_stamp(input) != *previous)
    })
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    metadata.is_file().then(|| FileStamp {
        length: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn prune_generations(
    root: &Path,
    keep: &[String],
    failed: &[String],
    pinned: &[std::sync::Weak<PublishedGeneration>],
) {
    let path = root.join(".akibiyori-preview-state/generations");
    let Ok(entries) = fs::read_dir(&path) else {
        return;
    };
    for entry in entries.flatten() {
        let candidate = entry.path();
        let id = entry.file_name().to_string_lossy().into_owned();
        let is_pinned = pinned.iter().any(|weak| {
            weak.upgrade()
                .is_some_and(|generation| generation.id == id && Arc::strong_count(&generation) > 1)
        });
        if keep.iter().any(|candidate| candidate == &id)
            || failed.iter().any(|candidate| candidate == &id)
            || is_pinned
        {
            continue;
        }
        let owned = fs::read(candidate.join(GENERATION_MARKER))
            .is_ok_and(|bytes| bytes == b"akibiyori-preview-generation-v1\n");
        if owned
            && fs::symlink_metadata(&candidate)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        {
            let _ = fs::remove_dir_all(candidate);
        }
    }
}

fn check_preview_root(root: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => Err(Error::Invalid(
            format!("preview output {} must be a real directory", root.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::read(root, e)),
    }
}

fn ensure_owned_contents(root: &Path) -> Result<(), Error> {
    let state = root.join(".akibiyori-preview-state");
    if let Ok(metadata) = fs::symlink_metadata(&state)
        && (metadata.file_type().is_symlink() || !metadata.is_dir())
    {
        return Err(Error::Invalid(
            "preview state path must be a real directory".into(),
        ));
    }
    for entry in fs::read_dir(root).map_err(|e| Error::read(root, e))? {
        let entry = entry.map_err(|e| Error::read(root, e))?;
        if entry.path() != state {
            return Err(Error::Invalid(format!(
                "preview output {} contains an unowned entry",
                root.display()
            )));
        }
    }
    Ok(())
}

fn validate_state_contents(state: &Path) -> Result<(), Error> {
    let allowed = [OWNER_FILE, LOCK_FILE, "generations"];
    for entry in fs::read_dir(state).map_err(|e| Error::read(state, e))? {
        let entry = entry.map_err(|e| Error::read(state, e))?;
        if !allowed.iter().any(|name| entry.file_name() == *name) {
            return Err(Error::Invalid(
                "preview state contains an unowned entry".into(),
            ));
        }
        let metadata =
            fs::symlink_metadata(entry.path()).map_err(|e| Error::read(entry.path(), e))?;
        if metadata.file_type().is_symlink() {
            return Err(Error::Invalid(
                "preview state cannot contain symlinks".into(),
            ));
        }
    }
    Ok(())
}

fn validate_boundaries(options: &ServeOptions, root: &Path) -> Result<(), Error> {
    let config = absolute(&options.build.config)?;
    let config_canonical = config.canonicalize().map_err(|e| Error::read(&config, e))?;
    let root_canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if config.starts_with(root) || config_canonical.starts_with(&root_canonical) {
        return Err(Error::Invalid(
            "preview output cannot contain the config input".into(),
        ));
    }
    if let Some(assets) = &options.assets {
        let assets = absolute(assets)?;
        let metadata = fs::symlink_metadata(&assets).map_err(|e| Error::read(&assets, e))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(Error::Invalid(
                "preview assets must be a real directory".into(),
            ));
        }
        let assets_canonical = assets.canonicalize().map_err(|e| Error::read(&assets, e))?;
        if assets.starts_with(root)
            || root.starts_with(&assets)
            || config.starts_with(&assets)
            || assets_canonical.starts_with(&root_canonical)
            || root_canonical.starts_with(&assets_canonical)
            || config_canonical.starts_with(&assets_canonical)
        {
            return Err(Error::Invalid(
                "preview assets, output, and config trees must not overlap".into(),
            ));
        }
    }
    Ok(())
}

fn owner_identity(build: &BuildOptions) -> Result<Vec<u8>, Error> {
    let config = absolute(&build.config)?;
    let canonical = config.canonicalize().map_err(|e| Error::read(&config, e))?;
    let lexical_root = config
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    serde_json::to_vec(&(canonical, lexical_root, &build.base_path))
        .map_err(|e| Error::Invalid(format!("failed to encode preview identity: {e}")))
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

fn public_url(address: SocketAddr, base_path: &str, config: &Path) -> String {
    let route = Config::load(config)
        .ok()
        .and_then(|(config, _)| {
            config
                .pages
                .iter()
                .find(|page| page.route == "/")
                .or_else(|| config.pages.first())
                .map(|page| page.route.clone())
        })
        .unwrap_or_else(|| "/search/".into());
    format!(
        "http://{address}{}{}",
        base_path,
        if route.starts_with('/') {
            route
        } else {
            format!("/{route}")
        }
    )
}
